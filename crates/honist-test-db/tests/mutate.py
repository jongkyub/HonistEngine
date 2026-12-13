#!/usr/bin/env python3
"""Shows that the honist-test-db tests fail for a wrong version of the crate's source, one wrong
version at a time.

A wrong version is one or two text edits to crates/honist-test-db/src/lib.rs or src/compare.rs
that break a rule the copies keep: a template name that two migration sets share or that leaves
out part of what the template holds, a build that two sessions run at once, a template named
before its migrations are in it or while a session is open on it, a template that accepts
sessions, a build that takes what a copy would lose, a copy with other grants or another owner
than a migrated database, a refused clone that makes no copy, a copy error taken for a refused
clone, a comparison that passes two databases that differ, and so on. MUTANTS below lists them,
each with the tests whose failure catches it. `just check-test-db-mutants` runs this script.

Usage: python3 -I crates/honist-test-db/tests/mutate.py [WORD...]
With words, it runs only the wrong versions whose name holds one of them.

Work folder. The script copies the workspace's manifests, crates/, and contracts/src (honist-db
depends on honist-checkout, which reads the contract interface from there at compile time) into
target/test-db-mutants/workspace and builds there with a target folder of its own. shutil.copy
gives every copied file a fresh modification time, so cargo builds from the copy and not from a
stale fingerprint. The script never edits the repository's own files.

One wrong version. The script checks that the file it edits has the sha256 of the repository's
file, writes the edited text (each old text must occur exactly once), builds the crate's test binary, which
must succeed, starts a throwaway Postgres 18 of its own, runs the tests against it, stops it, and
writes the original bytes back. A server of its own for each run keeps a template that a wrong
version built from being copied by the next run: a template's name holds a digest of what it
holds, not of the code that built it. A wrong version is caught only when one of the tests MUTANTS
names for it fails. A failure of another test alone, a run that times out, or a failing equivalent
version is a problem, never a catch. EQUIVALENT lists the wrong versions that behave as the code
does, each with the reason, and they must pass every test.

Before the first wrong version, the unchanged copy must build and pass. The exit status is 0 only
when every wrong version is caught or equivalent as listed and every file is restored. Needs
PostgreSQL 18's initdb and pg_ctl, and its pg_dump, on PATH. Logs and results.tsv go to
target/test-db-mutants.
"""

import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

sys.stdout.reconfigure(line_buffering=True)

REPO = Path(__file__).resolve().parents[3]
CRATE = Path("crates") / "honist-test-db"
LIB = f"{CRATE}/src/lib.rs"
COMPARE = f"{CRATE}/src/compare.rs"
WORK = REPO / "target" / "test-db-mutants"
COPY = WORK / "workspace"
CARGO_TARGET = WORK / "cargo-target"
LOG_DIR = WORK / "logs"
CLUSTER = WORK / "cluster"
DATABASE_URL_VAR = "HONIST_TEST_DATABASE_URL"
PG_MAJOR = "18"
COPIED_FILES = ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"]
COPIED_DIRECTORIES = ["crates", "contracts/src"]
# A full run takes about 10 seconds. A build whose owner's session stays open waits 5 seconds at
# each rename before Postgres refuses it.
RUN_TIMEOUT_SECONDS = 300
BUILD_ERROR_TAIL = 2000
PANIC_SHOWN = 200
# Enough for the tests' own sessions: each holds a few at a time.
MAX_CONNECTIONS = 100

FAILED_LINE = re.compile(r"^test (\S+) \.\.\. FAILED", re.M)

# The crate's tests, by the name the test binary prints.
T_COPY = "tests::a_copy_and_a_fallback_copy_hold_what_a_migrated_database_holds"
T_CHANGED = "tests::a_changed_migration_gets_a_template_of_its_own"
T_NAME = "tests::a_change_to_the_roles_file_or_to_any_migration_changes_the_template_name"
T_MANY = "tests::many_migration_sets_get_as_many_template_names_that_postgres_keeps_whole"
T_ROLES = "tests::the_roles_file_runs_before_a_template_is_built"
T_TWO = "tests::two_sessions_that_find_no_template_build_one_and_both_get_a_copy"
T_FAILED = "tests::a_build_whose_migration_fails_names_no_template"
T_LOSES = "tests::a_build_whose_migrations_set_what_a_copy_loses_fails_and_names_no_template"
T_SESSION = "tests::a_template_accepts_no_session_and_both_copy_methods_copy_it"
T_LEFT_OVER = "tests::a_build_drops_a_building_database_that_a_dead_build_closed_to_sessions"
T_REFUSED = "tests::a_clone_that_postgres_refuses_is_made_with_wal_log_and_so_is_every_later_copy"
T_NO_REFUSAL = "tests::a_failed_clone_that_is_no_refusal_fails_the_copy"
T_GRANTS = "tests::a_copy_holds_the_database_grants_its_migrations_make"
T_PREFIX = "tests::a_database_whose_name_begins_with_a_template_name_is_no_template"
T_HELD = "tests::a_build_drops_a_building_database_that_a_dead_build_left_with_a_session_open"
T_MOVED = "tests::text_moved_between_a_migrations_description_and_its_sql_changes_the_template_name"
T_SAME = "compare::tests::two_copies_of_a_template_are_the_same_and_a_difference_made_by_hand_is_named"
T_PARTS = "compare::tests::each_part_of_a_snapshot_holds_a_difference_made_in_what_it_reads"
# The tests that build a template and use it.
BUILDS = [T_COPY, T_CHANGED, T_ROLES, T_TWO, T_SESSION, T_LEFT_OVER, T_GRANTS, T_PREFIX]

# Texts that more than one wrong version edits.
CLONE_REFUSED_ARM = "            Err(e) if refuses_clone(&e) => clone_refused.store(true, Ordering::Relaxed),"
RENAME = '    execute(conn, format!("ALTER DATABASE {BUILDING} RENAME TO {name}")).await;\n}'
CLOSE_TO_SESSIONS = ('    execute(\n        conn,\n        format!("ALTER DATABASE {BUILDING} ALLOW_CONNECTIONS false"),\n'
                     '    )\n    .await;\n')
REFUSE = "    refuse_what_a_copy_would_lose(conn, BUILDING).await;\n"
DIGEST_HEX_LEN = "const DIGEST_HEX_LEN: usize = 32;"


def compare_block(label: str, field: str) -> str:
    """The call of `assert_same_database` that compares one part of the two snapshots."""
    return (f'    assert_same(\n        &differ("{label}"),\n        expected,\n        actual,\n'
            f'        &want.{field},\n        &got.{field},\n    );\n')


@dataclass
class Mutant:
    name: str
    # (old text, new text) pairs, applied in order. Each old text occurs exactly once.
    edits: list[tuple[str, str]]
    # The tests whose failure catches it. None for an equivalent version.
    caught_by: list[str] | None
    # The file it edits, from the workspace root.
    file: str = LIB


def mutant(name: str, old: str, new: str, caught_by: list[str] | None, file: str = LIB) -> Mutant:
    return Mutant(name, [(old, new)], caught_by, file)


MUTANTS = [
    # The template's name.
    mutant("the digest leaves out each migration's SQL",
           "        field(migration.sql.as_str().as_bytes());\n", "", [T_NAME, T_MANY, T_CHANGED]),
    mutant("the digest leaves out roles.sql", "    field(roles_sql.as_bytes());\n", "", [T_NAME]),
    mutant("the digest leaves out each migration's version",
           "        field(&migration.version.to_le_bytes());\n", "", [T_NAME]),
    mutant("the digest leaves out whether a migration runs outside a transaction",
           "        field(&[u8::from(migration.no_tx)]);\n", "", [T_NAME]),
    mutant("the digest takes the migrations in the order of their descriptions, without versions",
           "    for migration in migrations\n        .iter()\n        .filter(|m| m.migration_type.is_up_migration())\n"
           "    {\n        field(&migration.version.to_le_bytes());\n",
           "    let mut sorted: Vec<_> = migrations\n        .iter()\n"
           "        .filter(|m| m.migration_type.is_up_migration())\n        .collect();\n"
           "    sorted.sort_by_key(|m| m.description.to_string());\n    for migration in sorted {\n",
           [T_NAME]),
    mutant("the name holds 4 hex digits of the digest", DIGEST_HEX_LEN,
           "const DIGEST_HEX_LEN: usize = 4;", [T_MANY]),
    mutant("the name holds none of the digest, one name for every migration set", DIGEST_HEX_LEN,
           "const DIGEST_HEX_LEN: usize = 0;", [T_NAME, T_MANY, T_CHANGED]),
    mutant("the template is found by a name that begins with its name",
           '"SELECT EXISTS (SELECT FROM pg_database WHERE datname = $1)"',
           "\"SELECT EXISTS (SELECT FROM pg_database WHERE datname LIKE $1 || '%')\"", [T_PREFIX]),
    # The build.
    mutant("the build takes no lock",
           '    sqlx::query("SELECT pg_advisory_lock($1)")\n        .bind(TEMPLATE_LOCK)\n'
           '        .execute(&mut *conn)\n        .await\n        .expect("lock the template build");\n',
           "", [T_TWO]),
    mutant("the build does not look for the template again once it holds the lock",
           "    if !exists(conn, &name).await {\n        build(conn, admin, migrations, &name).await;\n    }",
           "    build(conn, admin, migrations, &name).await;", [T_TWO]),
    mutant("the build's lock key is 0", "const TEMPLATE_LOCK: i64 = 0x0068_6f6e_746d_706c;",
           "const TEMPLATE_LOCK: i64 = 0;", None),
    mutant("roles.sql does not run before the template is looked for",
           "    run_roles_sql(conn, roles_sql).await;\n    let name = template_name(roles_sql, migrations);",
           "    let name = template_name(roles_sql, migrations);", [T_ROLES]),
    mutant("a building database that a dead build left is not dropped",
           '    execute(\n        conn,\n        format!("DROP DATABASE IF EXISTS {BUILDING} WITH (FORCE)"),\n    )\n    .await;\n',
           "", [T_LEFT_OVER]),
    mutant("the migrations run as the superuser, not honist_owner",
           "admin.clone().username(OWNER_ROLE).database(BUILDING)", "admin.clone().database(BUILDING)", BUILDS),
    Mutant("the template gets its name before the migrations run", [
        ("    let owner = PgPoolOptions::new()\n        .max_connections(1)\n"
         "        .connect_with(admin.clone().username(OWNER_ROLE).database(BUILDING))",
         '    execute(conn, format!("ALTER DATABASE {BUILDING} RENAME TO {name}")).await;\n'
         "    let owner = PgPoolOptions::new()\n        .max_connections(1)\n"
         "        .connect_with(admin.clone().username(OWNER_ROLE).database(name))"),
        (REFUSE + CLOSE_TO_SESSIONS + RENAME,
         "    refuse_what_a_copy_would_lose(conn, name).await;\n"
         + CLOSE_TO_SESSIONS.replace("{BUILDING}", "{name}") + "}"),
    ], [T_FAILED, T_LOSES]),
    mutant("the owner's session stays open at the rename", "    owner.close().await;\n", "", BUILDS),
    mutant("a finished template accepts sessions", CLOSE_TO_SESSIONS, "", [T_SESSION]),
    # What a copy would lose.
    mutant("the build takes a setting made with ALTER DATABASE or ALTER ROLE ... IN DATABASE",
           "    let mut found: Vec<String> = settings\n        .into_iter()\n"
           '        .map(|setting| format!("the setting for {setting}"))\n        .collect();',
           "    let _ = settings;\n    let mut found: Vec<String> = Vec::new();", [T_LOSES]),
    mutant("the build takes a connection limit", "    if limit != NO_CONNECTION_LIMIT {",
           "    if false && limit != NO_CONNECTION_LIMIT {", [T_LOSES]),
    mutant("the build takes a comment", "    if let Some(comment) = comment {",
           "    if let Some(comment) = comment.filter(|_| false) {", [T_LOSES]),
    Mutant("the template gets its name before the build looks for what a copy would lose", [
        (REFUSE, ""),
        (RENAME, RENAME.removesuffix("}") + "    refuse_what_a_copy_would_lose(conn, name).await;\n}"),
    ], [T_LOSES]),
    # The copy.
    mutant("the copy is owned by the superuser, not honist_owner",
           '"CREATE DATABASE {name} OWNER {OWNER_ROLE} TEMPLATE {template} STRATEGY {strategy}"',
           '"CREATE DATABASE {name} TEMPLATE {template} STRATEGY {strategy}"', [T_COPY, T_GRANTS]),
    mutant("a copy never sets file_copy_method = clone",
           '            sqlx::query("SET file_copy_method = clone")\n                .execute(&mut conn)\n'
           "                .await?;\n", "", None),
    mutant("every database error counts as a refused clone",
           "        .and_then(|e| e.code())\n        .is_some_and(|code| CLONE_REFUSALS.contains(&code.as_ref()))",
           "        .is_some()", [T_NO_REFUSAL]),
    mutant("only 22023 counts as a refused clone", 'const CLONE_REFUSALS: [&str; 2] = ["22023", "XX000"];',
           'const CLONE_REFUSALS: [&str; 1] = ["22023"];', [T_REFUSED]),
    mutant("a refused clone is never made again with wal_log", CLONE_REFUSED_ARM,
           CLONE_REFUSED_ARM.replace("Err(e) if refuses_clone", "Err(e) if false && refuses_clone"), [T_REFUSED]),
    mutant("every failed clone is made again with wal_log", CLONE_REFUSED_ARM,
           CLONE_REFUSED_ARM.replace("Err(e) if refuses_clone(&e)", "Err(_)"), [T_NO_REFUSAL]),
    # The copy's grants.
    mutant("the copy gets none of the template's database grants",
           '    copy_grants(&mut conn, &template, &name).await;\n    conn.close().await.expect("close");',
           '    conn.close().await.expect("close");', [T_COPY, T_GRANTS]),
    mutant("the grant copy leaves PUBLIC its default grants",
           '"REVOKE ALL ON DATABASE {database} FROM PUBLIC, {OWNER_ROLE};\\n"',
           '"REVOKE ALL ON DATABASE {database} FROM {OWNER_ROLE};\\n"', [T_COPY, T_GRANTS]),
    mutant("the grant copy leaves out each grant option",
           'let option = if grantable { " WITH GRANT OPTION" } else { "" };',
           'let option = if grantable && false { " WITH GRANT OPTION" } else { "" };', [T_GRANTS]),
    mutant("the grant copy skips every template", "    if !changed {\n        return;\n    }",
           "    if true || !changed {\n        return;\n    }", [T_COPY, T_GRANTS]),
    # A build that a dead build left behind, and the template's name.
    mutant("a building database that a dead build left with a session open is dropped without FORCE",
           '"DROP DATABASE IF EXISTS {BUILDING} WITH (FORCE)"', '"DROP DATABASE IF EXISTS {BUILDING}"',
           [T_HELD]),
    mutant("the digest takes each field without its length",
           '        digest.update(u64::try_from(bytes.len()).expect("length").to_le_bytes());\n', "",
           [T_MOVED]),
    # The comparison of two databases. A comparison that leaves out the owners, the grants, the
    # rights, or the database's own settings is not here: pg_dump's lines show each difference the
    # tests make in those parts, so the comparison still fails, at its pg_dump lines. Nor is one
    # that runs pg_dump without --create or with --no-owner --no-privileges: the owners, grants,
    # and database settings parts still show what the dump then leaves out.
    mutant("the comparison leaves out the pg_dump lines", compare_block("pg_dump lines", "dump"), "",
           [T_SAME], COMPARE),
    mutant("the comparison leaves out the migration rows", compare_block("migration rows", "history"), "",
           [T_SAME], COMPARE),
    mutant("the comparison reads the expected snapshot from the actual database",
           "let want = snapshot(admin, expected).await;", "let want = snapshot(admin, actual).await;",
           [T_SAME], COMPARE),
    mutant("the comparison reads the actual snapshot from the expected database",
           "let got = snapshot(admin, actual).await;", "let got = snapshot(admin, expected).await;",
           [T_SAME], COMPARE),
    mutant("a part's comparison never fails", "    if expected == actual {\n        return;\n    }",
           "    if true {\n        return;\n    }", [T_SAME], COMPARE),
    mutant("the migration history leaves out the checksum",
           '"SELECT version, description, success, checksum FROM _sqlx_migrations ORDER BY version"',
           "\"SELECT version, description, success, ''::bytea FROM _sqlx_migrations ORDER BY version\"",
           [T_SAME, T_PARTS], COMPARE),
    mutant("the owners are only those of the database and its schemas",
           "const FIRST_NORMAL_OID: i64 = 16_384;", "const FIRST_NORMAL_OID: i64 = i64::MAX;",
           [T_PARTS], COMPARE),
    mutant("the rights are only those of PUBLIC",
           "VALUES ('public'), ('honist_owner'), ('honist_http'), ('honist_worker')", "VALUES ('public')",
           [T_PARTS], COMPARE),
    mutant("the database's own settings leave out its comment",
           "coalesce(shobj_description(oid, 'pg_database'), 'none')", "'none'", [T_PARTS], COMPARE),
    mutant("the database's own settings leave out its connection limit",
           "SELECT 'connection limit', datconnlimit::text FROM", "SELECT 'connection limit', '-1' FROM",
           [T_PARTS], COMPARE),
    mutant("the database's own settings leave out the settings made on it",
           "FROM pg_db_role_setting s JOIN pg_database d ON d.oid = s.setdatabase\n"
           "WHERE d.datname = current_database()",
           "FROM pg_db_role_setting s JOIN pg_database d ON d.oid = s.setdatabase\nWHERE false",
           [T_PARTS], COMPARE),
    mutant("the grants leave out column grants",
           "    UNION ALL SELECT 'pg_class'::regclass, attrelid, attnum, attacl FROM pg_attribute\n", "",
           [T_PARTS], COMPARE),
    mutant("the rights leave out columns",
           "UNION ALL\nSELECT 'column', h.role, a.attrelid::regclass::text || '.' || quote_ident(a.attname), "
           "p.privilege,\n    has_column_privilege(h.role, a.attrelid, a.attnum, p.privilege)\n"
           "FROM holders h, own_classes c JOIN pg_attribute a ON a.attrelid = c.oid,\n"
           "    unnest(ARRAY['SELECT', 'INSERT', 'UPDATE', 'REFERENCES']) p(privilege)\n"
           "WHERE c.relkind IN ('r', 'v', 'm', 'p', 'f') AND a.attnum > 0 AND NOT a.attisdropped\n", "",
           [T_PARTS], COMPARE),
]

# The wrong versions that behave as the code does, by name, with the reason.
EQUIVALENT = {
    "the build's lock key is 0":
        "every build takes the lock with the same key, whatever its value, in the database the admin "
        "address names; advisory locks are per database, and nothing else takes one there (sqlx takes "
        "its migration lock in the database it migrates)",
    "a copy never sets file_copy_method = clone":
        "STRATEGY file_copy then copies each file of the template with the default file_copy_method, "
        "copy: the copy holds the same bytes and only takes longer and uses blocks of its own on the disk",
}


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def run(command: list[str], cwd: Path, env: dict[str, str], timeout: int | None = None):
    """Runs `command` in a process group of its own. When a time-out or an interrupt stops it,
    this ends the whole group, so no process it started outlives it."""
    with subprocess.Popen(command, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, start_new_session=True) as process:
        try:
            stdout, stderr = process.communicate(timeout=timeout)
        except BaseException:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            raise
    return subprocess.CompletedProcess(command, process.returncode, stdout, stderr)


def check_tools():
    for tool in ["initdb", "pg_ctl", "pg_dump"]:
        if shutil.which(tool) is None:
            sys.exit(f"{tool} is not on PATH; check-test-db-mutants needs PostgreSQL {PG_MAJOR}")
    for tool in ["pg_ctl", "pg_dump"]:
        version = subprocess.run([tool, "--version"], capture_output=True, text=True).stdout
        if f"PostgreSQL) {PG_MAJOR}." not in version:
            sys.exit(f"check-test-db-mutants needs PostgreSQL {PG_MAJOR}, and {tool} on PATH is: {version}")


class Server:
    """A throwaway Postgres 18 under CLUSTER, as `just db-up` starts one, with its socket in a
    short folder of TMPDIR, because a socket path holds about 100 bytes."""

    def __init__(self):
        self.data = CLUSTER / "data"
        self.socket = tempfile.mkdtemp(prefix="htdbm")
        self.url = f"postgres://postgres@localhost/postgres?host={self.socket}"

    def __enter__(self):
        shutil.rmtree(CLUSTER, ignore_errors=True)
        CLUSTER.mkdir(parents=True)
        for command in [
            ["initdb", f"--pgdata={self.data}", "--username=postgres", "--auth=trust", "--no-instructions"],
            ["pg_ctl", f"--pgdata={self.data}", f"--log={CLUSTER / 'postgres.log'}", "--wait", "start", "-o",
             f"-c listen_addresses='' -c unix_socket_directories='{self.socket}' "
             f"-c max_connections={MAX_CONNECTIONS} -c fsync=off -c synchronous_commit=off -c full_page_writes=off"],
        ]:
            result = subprocess.run(command, capture_output=True, text=True)
            if result.returncode != 0:
                self.__exit__()
                sys.exit(f"{' '.join(command)} failed:\n{result.stdout}\n{result.stderr}")
        return self

    def __exit__(self, *_):
        subprocess.run(["pg_ctl", f"--pgdata={self.data}", "--mode=immediate", "--wait", "stop"],
                       capture_output=True)
        shutil.rmtree(CLUSTER, ignore_errors=True)
        shutil.rmtree(self.socket, ignore_errors=True)


def copy_workspace():
    shutil.rmtree(COPY, ignore_errors=True)
    COPY.mkdir(parents=True)
    for name in COPIED_FILES:
        shutil.copy(REPO / name, COPY / name)
    for directory in COPIED_DIRECTORIES:
        shutil.copytree(REPO / directory, COPY / directory, copy_function=shutil.copy,
                        ignore=shutil.ignore_patterns("target"))


def build(env: dict[str, str]) -> tuple[str | None, str]:
    """Builds the crate's test binary in the copy. Returns its path, or None and the compiler's
    output."""
    result = run(["cargo", "test", "-p", "honist-test-db", "--lib", "--no-run", "--locked",
                  "--message-format=json"], COPY, env)
    if result.returncode != 0:
        return None, result.stderr + "\n".join(
            json.loads(line).get("message", {}).get("rendered") or ""
            for line in result.stdout.splitlines() if line.startswith("{"))
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if (message.get("reason") == "compiler-artifact" and message.get("executable")
                and message["target"]["name"] == "honist_test_db" and message["profile"]["test"]):
            return message["executable"], ""
    return None, "cargo built no test binary of honist_test_db"


@dataclass
class TestRun:
    failed: list[str]
    output: str
    # Why the run says nothing about the wrong version, when it does not.
    problem: str = ""


def run_tests(binary: str, env: dict[str, str]) -> TestRun:
    """Runs the test binary against a server of its own."""
    with Server() as server:
        try:
            result = run([binary], COPY / CRATE, dict(env, **{DATABASE_URL_VAR: server.url}), RUN_TIMEOUT_SECONDS)
        except subprocess.TimeoutExpired as timeout:
            return TestRun([], str(timeout.stdout or ""), f"timed out after {RUN_TIMEOUT_SECONDS} s")
    output = result.stdout + result.stderr
    failed = FAILED_LINE.findall(output)
    if result.returncode != 0 and not failed:
        return TestRun(failed, output, f"exit {result.returncode} with no failing test")
    return TestRun(failed, output)


def test_panic(output: str, test: str) -> str:
    """The message of the panic that failed `test`: the last one in its output, because a test may
    first watch a build panic in a task of its own."""
    section = re.search(rf"---- {re.escape(test)} stdout ----\n(.*?)(?=\n---- |\nfailures:\n|\Z)", output, re.S)
    panics = re.findall(r"panicked at [^\n]*\n(.*?)(?=\n\n|\nnote:|\nthread |\Z)", section.group(1) if section else "",
                        re.S)
    return " ".join(panics[-1].split())[:PANIC_SHOWN] if panics else ""


def check_mutants_apply(originals: dict[str, bytes]):
    names = [m.name for m in MUTANTS]
    if len(set(names)) != len(names):
        sys.exit(f"mutant names repeat: {sorted({n for n in names if names.count(n) > 1})}")
    if set(EQUIVALENT) != {m.name for m in MUTANTS if m.caught_by is None}:
        sys.exit("EQUIVALENT and the mutants without tests differ")
    for m in MUTANTS:
        text = originals[m.file].decode()
        for old, new in m.edits:
            count = text.count(old)
            if count != 1:
                sys.exit(f"{m.name}: {m.file} holds {count} copies of {old!r}, not one")
            if old == new:
                sys.exit(f"{m.name}: an edit changes nothing")
            text = text.replace(old, new)


def judge(m: Mutant, tests: TestRun) -> str:
    if tests.problem:
        return f"PROBLEM: {tests.problem}"
    if m.caught_by is None:
        return "PROBLEM: equivalent but fails" if tests.failed else "equivalent"
    if any(test in m.caught_by for test in tests.failed):
        return "CAUGHT"
    return "PROBLEM: only other tests fail" if tests.failed else "NOT CAUGHT"


def main():
    started = time.monotonic()
    check_tools()
    words = sys.argv[1:]
    selected = [m for m in MUTANTS if not words or any(word in m.name for word in words)]
    if not selected:
        sys.exit(f"no mutant name holds any of: {words}")
    originals = {file: (REPO / file).read_bytes() for file in sorted({m.file for m in MUTANTS})}
    check_mutants_apply(originals)

    shutil.rmtree(LOG_DIR, ignore_errors=True)
    LOG_DIR.mkdir(parents=True)
    copy_workspace()
    env = dict(os.environ, CARGO_TARGET_DIR=str(CARGO_TARGET), RUST_BACKTRACE="0")

    # Control: the unchanged copy builds and passes.
    binary, errors = build(env)
    if binary is None:
        sys.exit(f"the unchanged copy does not build:\n{errors[-BUILD_ERROR_TAIL:]}")
    control = run_tests(binary, env)
    (LOG_DIR / "control.log").write_text(control.output)
    if control.failed or control.problem or "test result: ok" not in control.output:
        sys.exit(f"the unchanged copy fails its tests: {control.problem} {control.failed}; see {LOG_DIR}/control.log")
    print(f"control (unchanged): the honist-test-db tests pass; {len(selected)} wrong versions to run")

    rows, bad = [], []
    for index, m in enumerate(selected, 1):
        path, original = COPY / m.file, originals[m.file]
        if sha256(path.read_bytes()) != sha256(original):
            sys.exit(f"{m.file} is not the original before {m.name!r}")
        log = [f"=== {m.name}\n--- {m.edits!r}"]
        failed, detail = [], ""
        try:
            text = original.decode()
            for old, new in m.edits:
                text = text.replace(old, new)
            path.write_bytes(text.encode())
            binary, errors = build(env)
            if binary is None:
                status = "PROBLEM: does not build"
                log.append(errors)
            else:
                tests = run_tests(binary, env)
                failed = tests.failed
                log.append(tests.output)
                status = judge(m, tests)
                # In the order MUTANTS names them: the first names the failure that shows the break.
                catching = [test for test in (m.caught_by or []) if test in failed]
                detail = (f"{catching[0]}: {test_panic(tests.output, catching[0])}" if catching
                          else EQUIVALENT.get(m.name, tests.problem))
        finally:
            path.write_bytes(original)
            (LOG_DIR / f"{index:02d}.log").write_text("\n".join(log))
        if sha256(path.read_bytes()) != sha256(original):
            sys.exit(f"restoring {m.file} after {m.name!r} left it changed")
        if status not in ("CAUGHT", "equivalent"):
            bad.append(m.name)
        print(f"{index:02d} {status:<10} {m.name} | {len(failed)} failing | {detail}")
        rows.append("\t".join([f"{index:02d}", m.name, status, ", ".join(failed), detail]))

    (WORK / "results.tsv").write_text(
        "\t".join(["#", "wrong version", "result", "failing tests", "catching test: its failure, or why equivalent"])
        + "\n" + "\n".join(rows) + "\n")
    for file, original in originals.items():
        if sha256((COPY / file).read_bytes()) != sha256(original):
            sys.exit(f"{file} differs from the original at the end")
    print(f"\n{len(selected) - len(bad)} of {len(selected)} wrong versions caught or equivalent; "
          f"every file restored; took {time.monotonic() - started:.0f} s")
    if bad:
        print("NOT CAUGHT OR A PROBLEM: " + "; ".join(bad))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
