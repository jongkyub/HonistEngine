check: check-rust check-contracts check-runtime-code check-vectors check-pages check-checkout-page

# Downloads the contracts' pinned dependencies and checks them against contracts/soldeer.lock.
[working-directory: 'contracts']
setup:
    forge soldeer install

# `just check-rust` (or `just check`) runs every Rust test, the database tests included, from a
# clean clone. It starts the throwaway Postgres of `db-up` when none is running and leaves it
# running for the next run; `just db-down` removes it.
[doc('Runs fmt, clippy, and every Rust test, the database tests included')]
check-rust: db-up
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo test --workspace --locked

# The end-to-end test of V1 on a local chain (crates/honist/tests/honist/e2e.rs): the real `honist`
# binary against anvil, the real checkout contract, and the throwaway Postgres of `db-up` walks the
# five points of docs/implementation-plan.md, "When V1 counts as done", and prints one line per
# point that holds. Its fifth point runs the grid tests of honist-order and honist-db through
# cargo, so the recipe builds every test binary first. `just check-rust` runs the same test among
# the binary's tests. Needs anvil and forge on PATH.
[doc('Runs the end-to-end test of V1 on anvil and prints one line per point that holds')]
e2e: db-up
    cargo test --workspace --locked --no-run
    cargo test --workspace --locked --test honist -- --exact e2e::the_five_points_of_v1_hold_on_a_local_chain --nocapture

# The tests with WalletConnect's real file, which the repository does not hold: the checkout page
# pays and the link page links through the file, the relay stand-in on 127.0.0.1, and a second
# page that plays the phone wallet (crates/honist-api/tests/api/checkout_page/pages/
# walletconnect_relay.rs), and `honist run` starts with the file and serves it as read
# (crates/honist/tests/honist/walletconnect.rs). HONIST_TEST_WALLETCONNECT_FILE names the file,
# `dist/index.umd.js` of `@walletconnect/universal-provider` 2.26.1. Not part of `just check`.
# Needs anvil on PATH and Playwright's chromium-headless-shell.
[doc("Runs the tests with WalletConnect's real file, which HONIST_TEST_WALLETCONNECT_FILE names")]
walletconnect: db-up
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -z "${HONIST_TEST_WALLETCONNECT_FILE:-}" ]; then
        echo "Set HONIST_TEST_WALLETCONNECT_FILE to dist/index.umd.js of @walletconnect/universal-provider 2.26.1." >&2
        exit 1
    fi
    cargo test -p honist-api --locked --test api -- --ignored walletconnect_relay
    cargo test -p honist --locked --test honist -- --ignored walletconnect

# Weakens each rule of the honist-db schema, roles, and codec one at a time and fails when no
# database test notices (crates/honist-db/tests/mutate.py). Not part of `just check`: it builds a
# copy of the workspace, starts throwaway Postgres 18 clusters of its own under target/db-mutants,
# and runs the database tests once per mutant. Needs PostgreSQL 18's initdb, pg_ctl, and psql on PATH.
[doc('Weakens each honist-db rule in turn and fails when no database test notices; takes over half an hour')]
check-db-mutants:
    python3 crates/honist-db/tests/mutate.py

# Applies one wrong version of the chain reader (crates/honist-chain/src) at a time and fails when a
# wrong version passes the chain tests (crates/honist-chain/tests/mutate.py). Not part of
# `just check`: it builds a copy of the workspace under target/chain-mutants and runs the chain
# tests once per wrong version, against the throwaway Postgres of `db-up` and anvil on PATH.
[doc('Applies each wrong version of the chain reader in turn and fails when the chain tests still pass; takes over an hour')]
check-chain-mutants: db-up
    python3 -I crates/honist-chain/tests/mutate.py

# Applies one wrong version of the honist-api source at a time and fails when a wrong version passes
# its tests: first each wrong version of the link page's and the payout page's script against the
# page script tests (crates/honist-api/tests/pages/mutate.js), then each wrong version of the Rust
# source against the API tests (crates/honist-api/tests/mutate.py). Not part of `just check`: it
# copies the pages under target/page-mutants and builds a copy of the workspace under
# target/api-mutants, and runs the API tests once per wrong version against the throwaway Postgres
# of `db-up`. Needs Node 20 or later on PATH.
[doc('Applies each wrong version of the honist-api source in turn and fails when its tests still pass; takes about five hours')]
check-api-mutants: db-up
    node crates/honist-api/tests/pages/mutate.js
    python3 -I crates/honist-api/tests/mutate.py

# Runs the link page's module (checkout-page/link.mjs) and the payout page's inline script in Node,
# with a stand-in wallet and a stand-in engine, and checks what each posts, asks the wallet, and
# shows (crates/honist-api/tests/pages). Needs Node 20 or later on PATH.
[doc('Runs the link page and payout page scripts against a stand-in wallet and engine')]
check-pages:
    node --test crates/honist-api/tests/pages/*.test.js

# Applies one wrong version of the honist-dispatch source or of the migration at a time and fails
# when a wrong version passes the dispatch tests (crates/honist-dispatch/tests/mutate.py). Not part
# of `just check`: it builds a copy of the workspace under target/dispatch-mutants and runs the
# crate's tests once per wrong version against the throwaway Postgres of `db-up`.
[doc('Applies each wrong version of the honist-dispatch source and of the migration in turn and fails when the dispatch tests still pass; takes about an hour')]
check-dispatch-mutants: db-up
    python3 -I crates/honist-dispatch/tests/mutate.py

# Applies one wrong version of crates/honist-test-db/src/lib.rs at a time and fails when a wrong
# version passes the crate's tests (crates/honist-test-db/tests/mutate.py). Not part of `just
# check`: it builds a copy of the workspace under target/test-db-mutants and runs the crate's tests
# once per wrong version, each time against a throwaway Postgres 18 of its own, because a template
# that a wrong version built would otherwise be copied by the next run. Needs PostgreSQL 18's
# initdb, pg_ctl, and pg_dump on PATH.
[doc('Applies each wrong version of the honist-test-db source in turn and fails when its tests still pass; takes about ten minutes')]
check-test-db-mutants:
    python3 -I crates/honist-test-db/tests/mutate.py

# Applies one wrong version of the honist binary's source (crates/honist/src) at a time and fails
# when a wrong version passes the binary's tests (crates/honist/tests/mutate.py). Not part of
# `just check`: it builds a copy of the workspace under target/honist-mutants and runs the binary's
# tests once per wrong version, one at a time, against the throwaway Postgres of `db-up` and anvil
# and forge on PATH.
[doc('Applies each wrong version of the honist binary in turn and fails when its tests still pass')]
check-honist-mutants: db-up
    python3 -I crates/honist/tests/mutate.py

[working-directory: 'contracts']
check-contracts:
    forge fmt --check
    forge build
    forge test

# Applies one wrong version of contracts/src/Checkout.sol at a time and fails when a wrong version
# that compiles passes the Foundry tests (contracts/test/mutate.py). Not part of `just check`: it
# copies contracts/ and test-vectors/ into target/contract-mutants and runs the tests twice per
# wrong version, once without the fuzz and invariant tests and once in full. Needs the contracts'
# dependencies (`just setup`) and Foundry on PATH.
[doc('Applies each wrong version of Checkout.sol in turn and fails when the Foundry tests still pass; takes 30 to 45 minutes')]
check-contract-mutants:
    python3 -I contracts/test/mutate.py

# The checkout page's script tests (checkout-page/test) under Node's own test runner: keccak, the
# ABI encoding against test-vectors/checkout-page.json, the permit domain, the decimal amount, the node
# batch, and the choice of payment method. Needs Node 20 or later on PATH. The browser tests of the
# page run in `check-rust`, with the API tests.
[doc('Runs the checkout page script tests under Node')]
[working-directory: 'checkout-page']
check-checkout-page:
    node --test test/*.test.mjs

# Reruns contracts/script/runtime-code.sh into a file of its own and fails when its output differs
# from contracts/src/Checkout.runtime.json, the code of Checkout.sol that the engine builds into its
# binary and computes the expected code hash from. Needs Foundry and jq on PATH.
[doc('Fails when a fresh build of Checkout.sol differs from contracts/src/Checkout.runtime.json')]
check-runtime-code:
    #!/usr/bin/env bash
    set -euo pipefail
    copy=$(mktemp -d)
    trap 'rm -rf "$copy"' EXIT
    contracts/script/runtime-code.sh "$copy/Checkout.runtime.json"
    diff -u contracts/src/Checkout.runtime.json "$copy/Checkout.runtime.json"

# Reruns test-vectors/generate.sh and fails when its output differs from test-vectors/checkout.json
# or test-vectors/checkout-page.json. It runs on a copy, because generate.sh rewrites the files next
# to it, and a check that rewrote the files would pass on its second run.
[doc('Fails when rerunning test-vectors/generate.sh changes test-vectors/checkout.json or checkout-page.json')]
check-vectors:
    #!/usr/bin/env bash
    set -euo pipefail
    copy=$(mktemp -d)
    trap 'rm -rf "$copy"' EXIT
    cp test-vectors/generate.sh test-vectors/checkout.inputs.json "$copy"
    "$copy/generate.sh" >/dev/null
    diff -u test-vectors/checkout.json "$copy/checkout.json"
    diff -u test-vectors/checkout-page.json "$copy/checkout-page.json"

# Signs the test-vector digests through a real AWS KMS key, checks every signature through
# `OrderSigner`, and prints the median and slowest time of 21 signing calls. Needs
# HONIST_KMS_KEY_ID, the id or ARN of an ECC_SECG_P256K1 SIGN_VERIFY key, and the credentials and
# region the AWS SDK's default chain finds. Not part of `just check`, because it needs an AWS account
# and each run makes 21 billed signing requests.
[doc('Signs the test vectors through a real AWS KMS key; needs HONIST_KMS_KEY_ID and makes 21 billed requests')]
check-kms-live:
    cargo test -p honist-keys --locked --test signing_key kms_live -- --ignored --nocapture

# The throwaway Postgres for the database tests: data and log under target/honist-pg, trust login
# over a Unix socket only, and no TCP port. A socket path may hold about 100 bytes, which a deep
# checkout overruns, so the socket gets a short directory of its own in TMPDIR, named after this
# checkout. The tests read the address from HONIST_TEST_DATABASE_URL and fail when no server
# answers there.
pg_major := "18"
pg_dir := justfile_directory() / "target" / "honist-pg"
pg_socket_dir := trim_end_match(env("TMPDIR", "/tmp"), "/") / "honist-pg-" + replace_regex(sha256(justfile_directory()), "^(.{12}).*$", "$1")
export HONIST_TEST_DATABASE_URL := "postgres://postgres@localhost/postgres?host=" + pg_socket_dir

# Starts the throwaway Postgres 18 unless it already runs. Needs PostgreSQL 18's `initdb` and
# `pg_ctl` on PATH (Homebrew: postgresql@18). Durability is off, because the data is thrown away.
[doc('Starts the throwaway Postgres 18 for the database tests unless it already runs')]
db-up:
    #!/usr/bin/env bash
    set -euo pipefail
    dir="{{ pg_dir }}"
    socket_dir="{{ pg_socket_dir }}"
    if pg_ctl status -D "$dir/data" >/dev/null 2>&1; then exit 0; fi
    version=$(pg_ctl --version)
    if [[ "$version" != *"PostgreSQL) {{ pg_major }}."* ]]; then
        echo "db-up needs PostgreSQL {{ pg_major }}, and pg_ctl on PATH is: $version" >&2
        exit 1
    fi
    rm -rf "$dir" "$socket_dir"
    mkdir -p "$dir"
    mkdir -m 700 "$socket_dir"
    initdb --pgdata="$dir/data" --username=postgres --auth=trust --no-instructions >/dev/null
    pg_ctl --pgdata="$dir/data" --log="$dir/postgres.log" --wait start \
        -o "-c listen_addresses='' -c unix_socket_directories='$socket_dir' -c max_connections=400 -c fsync=off -c synchronous_commit=off -c full_page_writes=off" \
        >/dev/null

# Stops the throwaway Postgres and deletes its data and socket directory.
db-down:
    #!/usr/bin/env bash
    set -euo pipefail
    dir="{{ pg_dir }}"
    if pg_ctl status -D "$dir/data" >/dev/null 2>&1; then
        pg_ctl --pgdata="$dir/data" --mode=immediate --wait stop >/dev/null
    fi
    rm -rf "$dir" "{{ pg_socket_dir }}"
