//! The end-to-end run of V1 on a local chain: the five points of `docs/implementation-plan.md`,
//! "When V1 counts as done", in order, on one deployment. One anvil, one database, and one
//! running `honist run` serve two apps, and each app has a webhook server of its own.
//!
//! Every step goes through a door that an operator, an app server, or a wallet uses. The operator
//! runs `honist migrate`, `honist contract add`, `honist app register`, and `honist run`, and the
//! developer proves the payout wallet on the payout page over HTTP. The app server creates and
//! reads orders over the API with its API key and checks every message its webhook server
//! receives. The wallet gets the receiver check from the engine's receiver route and pays through
//! the checkout contract. The test writes no status, message, or block into the database: it reads
//! the database only to wait until the chain reader has stored anvil's newest block, and every
//! assertion about a status rests on a message a webhook server received or on an answer of the
//! API. Time moves only on the chain, through anvil's own calls.
//!
//! Each point that holds prints one line with the values that show it. `just e2e` runs this test
//! alone with its output shown.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use alloy_primitives::{Address, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use honist_db::AppId;
use hyper::HeaderMap;
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::time::Instant;
use uuid::Uuid;

use crate::app::{PAYOUT_PAGE, printed, prove, text, token};
use crate::support::anvil::{Anvil, quantity};
use crate::support::engine::run_to_end;
use crate::support::hook::Hook;
use crate::support::{App, Deployment, SOON, USDC, checkout, post_order};

/// anvil reports its safe block this many blocks below its newest block, and its finalized block
/// twice as far below. Two keeps the run short: point 1 mines four blocks to finalize a payment,
/// and point 3 mines three blocks after the deadline to make a block past it safe. Two is also the
/// least that leaves a block past the deadline above the safe block after the engine has stored
/// the next block, which point 3 needs, and the least that leaves `LATER_BLOCK` between the block
/// that makes a payment safe and the block that finalizes it, which point 1 needs.
const SLOTS_IN_AN_EPOCH: u64 = 2;
const SAFE_LAG: u64 = SLOTS_IN_AN_EPOCH;
const FINALIZED_LAG: u64 = 2 * SLOTS_IN_AN_EPOCH;
/// The block point 1 mines after the block that brings anvil's safe block to the payment's block.
/// Once the engine has stored it, the poll of the chain reader that stored the block before it has
/// ended (see `purchase`).
const LATER_BLOCK: u64 = 1;
/// `ORDER_TTL`, an order's lifetime: one minute of chain time instead of the default fifteen. It
/// keeps short the stretch of chain time that point 3 skips to pass a deadline, so the chain's
/// clock runs at most about a minute ahead of the wall clock in point 4. Points 1, 2, and 4 pay
/// within seconds of creating their order.
const ORDER_TTL_SECONDS: u64 = 60;

/// The status code of a new signed order; of a lookup that found the order, and of a proof the
/// payout page took; and of a lookup of an order the app does not have.
const CREATED: u16 = 201;
const FOUND: u16 = 200;
const NOT_FOUND: u16 = 404;

/// A kind of order message the test receives, as `docs/requirements.md` gives it in its table of
/// messages and in its appendix, "Webhooks": the message's `type`, the order status it names, and
/// whether it adds the address of the wallet that paid (`unsafe` and `finalized` do).
struct Kind {
    name: &'static str,
    status: &'static str,
    payer: bool,
}

const UNSAFE: Kind = Kind {
    name: "unsafe",
    status: "unsafe",
    payer: true,
};
const FINALIZED: Kind = Kind {
    name: "finalized",
    status: "finalized",
    payer: true,
};
/// A reorg dropped the payment, and the order goes back to waiting.
const REVERSED: Kind = Kind {
    name: "reversed",
    status: "waiting",
    payer: false,
};
const EXPIRED: Kind = Kind {
    name: "expired",
    status: "expired",
    payer: false,
};

/// The fields of an order message's order snapshot that hold what the reply to `POST /v1/orders`
/// holds: the order's terms, its paying user, and the request id that created it. `received`
/// checks the order's id, receiver, status, and sequence on their own.
const REPLY_FIELDS: [&str; 6] = [
    "kind",
    "user_id",
    "token",
    "amount",
    "deadline",
    "request_id",
];

/// Standard Webhooks writes a webhook secret as this prefix and the base64 of the key's bytes.
const SECRET_PREFIX: &str = "whsec_";
/// Standard Webhooks writes an HMAC-SHA256 signature in `webhook-signature` as this prefix and the
/// signature's base64. The header may hold several, separated by spaces.
const SIGNATURE_PREFIX: &str = "v1,";

/// The workspace root, where cargo runs the grid tests.
const WORKSPACE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
/// The cargo that built these tests, which runs the grid tests.
const CARGO: &str = env!("CARGO");
/// The test binaries that hold `GRID_TESTS`: `crates/honist-order/tests/data_model_doc.rs` and
/// `crates/honist-db/tests/db`.
const GRID_TEST_TARGETS: [&str; 2] = ["data_model_doc", "db"];
/// The tests that cover the 28 cells of the order status grid (`docs/data-model.md`, "Order status
/// grid"), by the names their test binaries print.
const GRID_TESTS: [&str; 27] = [
    // honist-order: every cell of the grid that the doc holds against `transition`, and every
    // move of the doc's status table against its cell.
    "every_grid_cell_matches_transition",
    "every_status_table_move_sends_its_message",
    // honist-db: the database refuses every status move the grid does not list, and calls for the
    // message of each of the 28 cells.
    "order_status::a_status_moves_only_along_the_grid",
    "order_status::the_message_each_history_row_calls_for_follows_the_grid",
    // honist-db: every move writes its history row and its message together.
    "order_status::every_update_raises_the_sequence_by_exactly_one",
    "order_status::every_update_has_its_history_row_at_commit",
    "order_status::a_history_row_is_a_status_change_exactly_when_its_statuses_differ",
    "order_status::an_order_message_has_the_kind_its_history_row_calls_for",
    "order_status::a_history_row_that_calls_for_a_message_has_it_at_commit",
    "order_status::a_history_row_has_a_sequence_of_at_least_one",
    // honist-db: column a, a matching payment, and column g, a payment without its transfer.
    "order_status::an_unsafe_order_points_at_a_record_and_carries_its_payer",
    "order_status::an_order_points_only_at_a_record_with_its_terms_digest",
    "order_status::an_order_starts_pointing_only_at_a_live_record_with_its_transfer",
    "order_status::an_applied_record_without_its_transfer_pays_no_order",
    "order_status::an_order_points_only_at_a_record_that_names_it",
    "order_status::two_orders_never_share_a_terms_digest",
    "order_status::no_unsafe_message_commits_without_a_matching_payment_record",
    // honist-db: column b, a dropped payment.
    "order_status::no_unsafe_order_points_at_a_dropped_record_at_commit",
    "order_status::a_reorg_that_moves_the_unsafe_order_off_its_dropped_record_commits",
    "order_status::a_record_restored_while_its_unsafe_order_points_at_it_commits",
    "order_status::a_finalized_order_whose_record_is_dropped_commits",
    "order_status::an_unsafe_order_goes_back_to_waiting_only_from_a_dropped_record",
    "order_status::a_restored_record_pays_its_order_again",
    "order_status::a_drop_and_a_payment_of_one_record_at_the_same_moment_do_not_both_commit",
    "order_status::a_record_drop_at_one_snapshot_per_transaction_is_refused",
    // honist-db: column c, the expiry, and column e, the finality.
    "order_status::an_order_expires_only_while_no_live_record_carries_its_terms",
    "order_status::an_order_becomes_finalized_only_while_its_record_is_live",
];
/// How long cargo may take to run the grid tests. `just e2e` and `just check` build every test
/// binary first, so there cargo builds nothing and the run takes seconds. The bound leaves room for
/// a build of the two test binaries where none is built yet, as in the work copy of
/// `just check-honist-mutants`.
const GRID_TESTS_LIMIT: Duration = Duration::from_secs(600);

alloy_sol_types::sol! {
    /// The one call of the token this test makes: a holder's balance.
    interface Balance {
        function balanceOf(address holder) external view returns (uint256);
    }
}

#[tokio::test]
async fn the_five_points_of_v1_hold_on_a_local_chain() {
    let started = Instant::now();
    // `honist migrate` runs inside `Deployment::with_epoch`.
    let mut deployment = Deployment::with_epoch(SLOTS_IN_AN_EPOCH).await;
    deployment.set("ORDER_TTL", &ORDER_TTL_SECONDS.to_string());
    let contract = deployment.contract;
    assert!(
        deployment.add_contract(&contract).await,
        "honist contract add refused the checkout contract deployed in block {}",
        contract.deployed
    );
    let first_hook = Hook::start().await;
    let first_page = register(&mut deployment, "shop", &first_hook).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let first = prove_payout(&address, first_page).await;
    println!(
        "set up: checkout contract {} added from block {} with code hash {}; app {} registered \
         with payout wallet {}",
        contract.address,
        contract.deployed,
        contract.code_hash,
        first.id.as_uuid(),
        first.payout
    );

    let purchased = purchase(&deployment, &address, &first, &first_hook).await;
    reorg(&deployment, &address, &first, &first_hook).await;
    expiry(&deployment, &address, &first, &first_hook).await;
    two_apps(&mut deployment, &address, &first_hook, &purchased).await;
    deployment.stop(engine).await;
    grid().await;
    println!("the five points held in {:?}", started.elapsed());
}

/// A registration as `honist app register` prints it, before the payout wallet is proven.
struct Registration {
    app_id: String,
    api_key: String,
    webhook_secret: String,
    page: String,
}

/// Runs `honist app register` for an app whose webhook server is `hook`, and keeps what it printed.
/// Its secrets and its page token become markers, which no output of the binary may hold.
async fn register(deployment: &mut Deployment, name: &str, hook: &Hook) -> Registration {
    let args = [
        "app",
        "register",
        "--name",
        name,
        "--webhook-url",
        hook.url.as_str(),
    ];
    let (status, command) = run_to_end(&args, deployment.env()).await;
    assert!(
        status.success(),
        "honist app register of {name} failed:\n{}",
        command.lines().join("\n")
    );
    let printed = printed(&command);
    let registration = Registration {
        app_id: text(&printed, "app_id").to_owned(),
        api_key: text(&printed, "api_key").to_owned(),
        webhook_secret: text(&printed, "webhook_secret").to_owned(),
        page: token(text(&printed, "page_address")).to_owned(),
    };
    for secret in [
        &registration.api_key,
        &registration.webhook_secret,
        &registration.page,
    ] {
        deployment.markers.add(secret);
    }
    deployment.markers.assert_absent_from(&command.stderr());
    registration
}

/// Proves a payout wallet of a new test key on the registration's payout page of the engine at
/// `address`, as the developer does, and returns the app that the proof brings into being.
async fn prove_payout(address: &str, registration: Registration) -> App {
    let wallet = PrivateKeySigner::random();
    let page = json!({"page": registration.page});
    let proving = prove(address, PAYOUT_PAGE, &page, &wallet);
    let (status, proven) = within("the payout page", "the proof", proving).await;
    assert_eq!(
        status, FOUND,
        "the payout page did not take the proof of app {}: {proven}",
        registration.app_id
    );
    assert_eq!(text(&proven, "app_id"), registration.app_id, "{proven}");
    App {
        id: AppId::from_uuid(Uuid::parse_str(&registration.app_id).expect("app id")),
        api_key: registration.api_key,
        webhook_secret: registration.webhook_secret,
        payout: wallet.address(),
    }
}

/// Point 1. The app server creates an order, a wallet pays it through the checkout contract, and
/// the app's webhook server receives `unsafe`. While anvil's safe block holds the payment and its
/// finalized block does not, the order stays `unsafe` and no `finalized` comes. Once the finalized
/// block holds the payment, `finalized` comes. Each message is signed with the app's webhook
/// secret and carries the order's terms and the wallet that paid. The receiver's USDC rises by the
/// order's amount. Returns the order's id.
async fn purchase(deployment: &Deployment, address: &str, app: &App, hook: &Hook) -> String {
    let point = "point 1, a purchase";
    let anvil = &deployment.anvil;
    let before = usdc_balance(anvil, app).await;
    let order = create_order(deployment, address, app, "purchase", point).await;
    let id = text(&order, "id").to_owned();
    let amount: U256 = text(&order, "amount").parse().expect("amount");
    reads(point, address, app, &id, "waiting").await;

    let (paid_in, payer) = pay(anvil, address, app, &order, point).await;
    received(point, hook, app, &order, Some(payer), &UNSAFE, 1).await;
    reads(point, address, app, &id, "unsafe").await;
    let after = usdc_balance(anvil, app).await;
    assert_eq!(
        after,
        before + amount,
        "{point}: the receiver's USDC went from {before} to {after}, and the order's amount is \
         {amount}"
    );

    // The chain reader runs one poll at a time (`ChainReader::run`). A poll with no reorg to
    // recover from reads the providers' heads once and stores the blocks up to them, and only then
    // reads the safe and the finalized level and runs the steps at them, finality among them,
    // before it returns (`ChainReader::poll_once`). The poll that stored the block that brings the
    // safe block to the payment's block read its heads before the test saw that block stored, so
    // before anvil mined `LATER_BLOCK`, and so a later poll stores `LATER_BLOCK`. That later poll
    // starts only once the first has returned. So once the engine has stored `LATER_BLOCK`, the
    // first poll has run its finality step, with anvil's levels from before or after
    // `LATER_BLOCK`. Levels only rise, so the safe block read before `LATER_BLOCK` and the
    // finalized block read after it bound the levels that step used.
    anvil.mine(SAFE_LAG).await;
    deployment.wait_stored_head().await;
    let safe = number(&block(anvil, "safe").await);
    anvil.mine(LATER_BLOCK).await;
    deployment.wait_stored_head().await;
    let later = anvil.head().await;
    let finalized_below = number(&block(anvil, "finalized").await);
    assert!(
        safe >= paid_in && finalized_below < paid_in,
        "{point}: anvil's safe block {safe} and finalized block {finalized_below} do not lie on \
         both sides of the payment's block {paid_in}"
    );
    let moment = format!(
        "{point}, while anvil's finalized block {finalized_below} is below the payment's block \
         {paid_in} and its safe block {safe} is not, once the engine has stored block {later}"
    );
    reads(&moment, address, app, &id, "unsafe").await;
    let early: Vec<String> = messages_of(hook, &id)
        .into_iter()
        .filter(|message| message.starts_with(FINALIZED.name))
        .collect();
    assert!(
        early.is_empty(),
        "{moment}: the app's webhook server received {early:?}"
    );

    anvil.mine(FINALIZED_LAG - SAFE_LAG - LATER_BLOCK).await;
    let finalized = number(&block(anvil, "finalized").await);
    assert!(
        finalized >= paid_in,
        "{point}: anvil's finalized block {finalized} is below the payment's block {paid_in}"
    );
    received(point, hook, app, &order, Some(payer), &FINALIZED, 2).await;
    reads(point, address, app, &id, "finalized").await;
    println!(
        "{point} holds: order {id} was paid in block {paid_in} by {payer}, and the receiver's \
         USDC went from {before} to {after}; `unsafe` came as sequence 1; while anvil's safe block \
         was {safe} and its finalized block {finalized_below}, once the engine had stored block \
         {later}, the API read the order as unsafe and no `finalized` had come; `finalized` came \
         as sequence 2 once anvil's finalized block was {finalized}; each message was signed with \
         the app's webhook secret and carried the payer {payer} and the order's kind, user, \
         token, amount, deadline, and request id as `POST /v1/orders` gave them, with the app's \
         payout wallet as the receiver; the API reads the order as finalized"
    );
    id
}

/// Point 2. A second order is paid, and once `unsafe` has come, anvil replaces the payment's block
/// with a block that holds no transaction. The app's webhook server receives `reversed`, and the
/// API reads the order as waiting again.
async fn reorg(deployment: &Deployment, address: &str, app: &App, hook: &Hook) {
    let point = "point 2, a reorg that drops the payment";
    let anvil = &deployment.anvil;
    let order = create_order(deployment, address, app, "reorged", point).await;
    let id = text(&order, "id").to_owned();
    let (paid_in, payer) = pay(anvil, address, app, &order, point).await;
    received(point, hook, app, &order, Some(payer), &UNSAFE, 1).await;

    let head = anvil.head().await;
    assert_eq!(
        head, paid_in,
        "{point}: anvil's newest block is {head}, not the payment's block {paid_in}, so replacing \
         the newest block would not drop the payment"
    );
    let finalized = number(&block(anvil, "finalized").await);
    assert!(
        finalized < paid_in,
        "{point}: anvil's finalized block {finalized} already holds the payment's block {paid_in}"
    );
    let replaced = block(anvil, &format!("{paid_in:#x}")).await;
    anvil.reorg(1).await;
    let replacement = block(anvil, &format!("{paid_in:#x}")).await;
    assert_ne!(
        replacement["hash"], replaced["hash"],
        "{point}: anvil did not replace block {paid_in}"
    );
    assert_eq!(
        replacement["transactions"],
        json!([]),
        "{point}: the block that replaced block {paid_in} holds transactions"
    );

    received(point, hook, app, &order, Some(payer), &REVERSED, 2).await;
    let read = reads(point, address, app, &id, "waiting").await;
    assert_eq!(read["payer"], Value::Null, "{point}: {read}");
    println!(
        "{point} holds: order {id} was paid in block {paid_in} ({}), and `unsafe` came as sequence \
         1; anvil replaced block {paid_in} with {}, which holds no transaction; `reversed` came as \
         sequence 2, signed with the app's webhook secret; the API reads the order as waiting, with \
         no payer",
        replaced["hash"].as_str().unwrap_or_default(),
        replacement["hash"].as_str().unwrap_or_default()
    );
}

/// Point 3. A third order is never paid. anvil makes a block past its deadline, and the order
/// stays open while anvil's safe block is still before the deadline. Once the safe block is past
/// the deadline, the app's webhook server receives `expired`.
async fn expiry(deployment: &Deployment, address: &str, app: &App, hook: &Hook) {
    let point = "point 3, expiry";
    let anvil = &deployment.anvil;
    let order = create_order(deployment, address, app, "unpaid", point).await;
    let id = text(&order, "id").to_owned();
    let deadline = order["deadline"].as_u64().expect("deadline");

    // anvil mines the first block past the deadline and then more blocks, one at a time, until the
    // safe block is the last one before the deadline. The engine stores each block before anvil
    // mines the next, so the poll that stored the first block past the deadline has ended before
    // the read.
    anvil
        .rpc("evm_setNextBlockTimestamp", json!([deadline + 1]))
        .await;
    for _ in 0..SAFE_LAG {
        anvil.mine(1).await;
        deployment.wait_stored_head().await;
    }
    let newest = block(anvil, "latest").await;
    let safe = block(anvil, "safe").await;
    assert!(
        time(&newest) > deadline && time(&safe) <= deadline,
        "{point}: anvil's newest block {} (time {}) and safe block {} (time {}) do not lie on \
         both sides of the deadline {deadline}",
        number(&newest),
        time(&newest),
        number(&safe),
        time(&safe)
    );
    reads(point, address, app, &id, "waiting").await;
    let early = messages_of(hook, &id);
    assert!(
        early.is_empty(),
        "{point}: order {id} has messages while anvil's safe block is before its deadline: \
         {early:?}"
    );

    anvil.mine(1).await;
    let safe_past = block(anvil, "safe").await;
    assert!(
        time(&safe_past) > deadline,
        "{point}: anvil's safe block {} (time {}) is not past the deadline {deadline}",
        number(&safe_past),
        time(&safe_past)
    );
    let expired = received(point, hook, app, &order, None, &EXPIRED, 1).await;
    assert_eq!(expired["data"]["reason"], "deadline", "{point}: {expired}");
    reads(point, address, app, &id, "expired").await;
    println!(
        "{point} holds: order {id} has the deadline {deadline}; while anvil's newest block {} \
         (time {}) was past it and the safe block {} (time {}) was not, the API read the order \
         as waiting and no message came; once the safe block was {} (time {}), `expired` came \
         with the reason deadline as sequence 1, signed with the app's webhook secret; the API \
         reads the order as expired",
        number(&newest),
        time(&newest),
        number(&safe),
        time(&safe),
        number(&safe_past),
        time(&safe_past)
    );
}

/// Point 4. A second app is registered the same way and has an order paid. Its API key reads the
/// first app's order and gets the answer an unknown order gets, and reads its own order. The first
/// app's webhook server never received a message of the second app's order.
async fn two_apps(deployment: &mut Deployment, address: &str, first_hook: &Hook, first: &str) {
    let point = "point 4, two apps";
    let hook = Hook::start().await;
    let registration = register(deployment, "second shop", &hook).await;
    let app = prove_payout(address, registration).await;
    let order = create_order(deployment, address, &app, "second-app", point).await;
    let id = text(&order, "id").to_owned();
    let (paid_in, payer) = pay(&deployment.anvil, address, &app, &order, point).await;
    received(point, &hook, &app, &order, Some(payer), &UNSAFE, 1).await;

    let (status, answer) = read_order(point, address, &app.api_key, first).await;
    let unknown = Uuid::now_v7().to_string();
    let (unknown_status, unknown_answer) = read_order(point, address, &app.api_key, &unknown).await;
    assert_eq!(
        status, NOT_FOUND,
        "{point}: the second app's key read the first app's order {first}: {answer}"
    );
    assert_eq!(
        (status, &answer),
        (unknown_status, &unknown_answer),
        "{point}: the answer for the first app's order differs from the answer for an unknown \
         order"
    );
    reads(point, address, &app, &id, "unsafe").await;
    let leaked: Vec<String> = first_hook
        .received()
        .iter()
        .map(|(_, body)| String::from_utf8_lossy(body).into_owned())
        .filter(|body| body.contains(&id))
        .collect();
    assert!(
        leaked.is_empty(),
        "{point}: the first app's webhook server received messages of the second app's order \
         {id}: {leaked:?}"
    );
    println!(
        "{point} holds: app {} registered, and its order {id} was paid in block {paid_in}, with \
         `unsafe` at its own webhook server; its key reads the first app's order {first} as \
         {status} {}, the same answer as for the unknown order {unknown}, and its own order as \
         unsafe; the first app's webhook server holds {} messages, none of order {id}",
        app.id.as_uuid(),
        answer["code"].as_str().unwrap_or_default(),
        first_hook.received().len()
    );
}

/// Point 5. Runs the tests that cover the 28 cells of the order status grid, by name, and fails
/// unless every named test ran and passed.
async fn grid() {
    let point = "point 5, the grid";
    let mut command = tokio::process::Command::new(CARGO);
    // cargo compiles with the rustc next to it, of the toolchain that built these tests. cargo
    // runs rustc for a registry dependency inside that dependency's folder, where the workspace's
    // rust-toolchain.toml does not apply. There rustup's `rustc` takes its default toolchain,
    // unless `RUSTUP_TOOLCHAIN` names one, as it does when cargo runs these tests.
    command
        .env("RUSTC", Path::new(CARGO).with_file_name("rustc"))
        .current_dir(WORKSPACE)
        .args(["test", "--locked", "--workspace"]);
    for target in GRID_TEST_TARGETS {
        command.args(["--test", target]);
    }
    command
        .args(["--", "--exact"])
        .args(GRID_TESTS)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(GRID_TESTS_LIMIT, command.output())
        .await
        .unwrap_or_else(|_| {
            panic!("{point}: cargo did not run the grid tests within {GRID_TESTS_LIMIT:?}")
        })
        .expect("run cargo");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let passed: BTreeSet<&str> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("test ")?.strip_suffix(" ... ok"))
        .collect();
    let named: BTreeSet<&str> = GRID_TESTS.into_iter().collect();
    let missing: Vec<&&str> = named.difference(&passed).collect();
    assert!(
        output.status.success() && missing.is_empty() && passed == named,
        "{point}: {} of the {} grid tests named ran and passed, and these did not: \
         {missing:?}\n{stdout}\n{}",
        passed.len(),
        named.len(),
        String::from_utf8_lossy(&output.stderr)
    );
    println!(
        "{point} holds: the {} tests that cover the 28 cells of the order status grid ran and \
         passed, {} of honist-order and {} of honist-db",
        passed.len(),
        passed.iter().filter(|name| !name.contains("::")).count(),
        passed.iter().filter(|name| name.contains("::")).count()
    );
}

/// Mines a block and waits until the engine has stored it, then creates an order for `app` over
/// the API with `request_id`, as the app server does, and returns the reply. The new block keeps
/// the engine's newest stored block young, as Base's blocks every 0.2 s do: the engine refuses a
/// new order while that block is more than 30 seconds old.
async fn create_order(
    deployment: &Deployment,
    address: &str,
    app: &App,
    request_id: &str,
    point: &str,
) -> Value {
    deployment.anvil.mine(1).await;
    deployment.wait_stored_head().await;
    let (status, order) = within(
        point,
        "POST /v1/orders",
        post_order(address, app, request_id),
    )
    .await;
    assert_eq!(status, CREATED, "{point}: POST /v1/orders: {order}");
    assert_eq!(
        order["request_id"], request_id,
        "{point}: POST /v1/orders names another request id: {order}"
    );
    order
}

/// Pays `order`, the reply of `POST /v1/orders`, through the checkout contract as
/// `checkout::pay` does, and returns the block the payment is in and the wallet that sent it, read
/// from that block on anvil. The contract takes the amount from the wallet that calls `pay`, and
/// records that wallet as the payer.
async fn pay(
    anvil: &Anvil,
    address: &str,
    app: &App,
    order: &Value,
    point: &str,
) -> (u64, Address) {
    let paying = checkout::pay(anvil, address, app.id, order);
    let paid_in = within(point, "the payment", paying).await;
    let contract = address_in(&order["checkout_contract"]["address"]);
    assert!(
        contract.is_some(),
        "{point}: no checkout contract in {order}"
    );
    let paid = anvil
        .rpc(
            "eth_getBlockByNumber",
            json!([format!("{paid_in:#x}"), true]),
        )
        .await;
    let senders: Vec<Option<Address>> = paid["transactions"]
        .as_array()
        .unwrap_or_else(|| panic!("{point}: block {paid_in} lists no transactions: {paid}"))
        .iter()
        .filter(|transaction| address_in(&transaction["to"]) == contract)
        .map(|transaction| address_in(&transaction["from"]))
        .collect();
    let [Some(payer)] = senders[..] else {
        panic!("{point}: block {paid_in} does not hold one call of the checkout contract: {paid}");
    };
    (paid_in, payer)
}

/// Runs one step that waits on the engine, such as a request or a payment, and fails with a text
/// that names the step when it has not ended within `SOON`.
async fn within<T>(point: &str, step: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(SOON, future)
        .await
        .unwrap_or_else(|_| panic!("{point}: {step} did not end within {SOON:?}"))
}

/// `GET /v1/orders/{id}` with `api_key`: the status code and the body.
async fn read_order(point: &str, address: &str, api_key: &str, id: &str) -> (u16, Value) {
    within(point, &format!("GET /v1/orders/{id}"), async {
        let response = reqwest::Client::new()
            .get(format!("http://{address}/v1/orders/{id}"))
            .bearer_auth(api_key)
            .send()
            .await
            .expect("request");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    })
    .await
}

/// Reads order `id` over the API with `app`'s key, checks that the API finds it with `status`, and
/// returns the reply.
async fn reads(point: &str, address: &str, app: &App, id: &str, status: &str) -> Value {
    let (code, order) = read_order(point, address, &app.api_key, id).await;
    assert_eq!(code, FOUND, "{point}: GET /v1/orders/{id}: {order}");
    assert_eq!(
        order["status"], status,
        "{point}: the API reads order {id} as {}, not {status}: {order}",
        order["status"]
    );
    order
}

/// Waits until `hook` has received the `kind` message of `order`, the reply of `POST /v1/orders`,
/// checks its signature with `app`'s webhook secret, and checks every field `docs/requirements.md`
/// gives that kind of message: the order's status and sequence; each field of `REPLY_FIELDS` as
/// the reply gave it; `app`'s payout wallet as the receiver; and `payer`, the wallet that paid the
/// order, as the payer of a kind that adds one, and no payer in a kind that does not. Returns the
/// message's body.
async fn received(
    point: &str,
    hook: &Hook,
    app: &App,
    order: &Value,
    payer: Option<Address>,
    kind: &Kind,
    sequence: i64,
) -> Value {
    let id = text(order, "id");
    let name = kind.name;
    let found = hook
        .wait_for(SOON, |_, body| {
            let message: Value = serde_json::from_slice(body).unwrap_or_default();
            message["type"] == name && message["data"]["order"]["id"] == id
        })
        .await;
    let Some((headers, body)) = found else {
        panic!(
            "{point}: the webhook server of app {} received no `{name}` message of order {id} \
             within {SOON:?}; it received {:?}",
            app.id.as_uuid(),
            summary(hook)
        );
    };
    assert_signed(point, &app.webhook_secret, &headers, &body);
    let message: Value = serde_json::from_slice(&body).expect("a JSON body");
    let data = &message["data"];
    let snapshot = &data["order"];
    assert_eq!(
        (&snapshot["status"], &snapshot["sequence"]),
        (&json!(kind.status), &json!(sequence)),
        "{point}: the `{name}` message of order {id} names another status or sequence: {message}"
    );
    for field in REPLY_FIELDS {
        assert!(
            !order[field].is_null() && snapshot[field] == order[field],
            "{point}: the `{name}` message of order {id} has the {field} {}, and the reply of \
             POST /v1/orders has {}: {message}",
            snapshot[field],
            order[field]
        );
    }
    assert_eq!(
        address_in(&snapshot["receiver"]),
        Some(app.payout),
        "{point}: the `{name}` message of order {id} names another receiver than the app's \
         payout wallet {}: {message}",
        app.payout
    );
    let paid_by = kind.payer.then(|| {
        payer.unwrap_or_else(|| panic!("{point}: a `{name}` message of an order no wallet paid"))
    });
    assert_eq!(
        address_in(&data["payer"]),
        paid_by,
        "{point}: the `{name}` message of order {id} carries the payer {}, and the payer it \
         should carry is {paid_by:?}: {message}",
        data["payer"]
    );
    message
}

/// The address a field holds, or `None` when the field is absent or null.
fn address_in(field: &Value) -> Option<Address> {
    (!field.is_null()).then(|| {
        serde_json::from_value(field.clone())
            .unwrap_or_else(|error| panic!("{field} is not an address: {error}"))
    })
}

/// Checks the signature of a received message as an app server does, with code of this test's own
/// and not the engine's: the Standard Webhooks scheme of `docs/requirements.md` (appendix,
/// "Webhooks"), an HMAC-SHA256 over `{webhook-id}.{webhook-timestamp}.{body}` keyed with the bytes
/// of the webhook secret, in `webhook-signature` as `v1,` and its base64.
fn assert_signed(point: &str, secret: &str, headers: &HeaderMap, body: &[u8]) {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_else(|| panic!("{point}: the message has no {name} header"))
            .to_owned()
    };
    let id = header("webhook-id");
    let timestamp = header("webhook-timestamp");
    let signatures = header("webhook-signature");
    let key = STANDARD
        .decode(secret.strip_prefix(SECRET_PREFIX).expect("a whsec_ secret"))
        .expect("the secret's base64");
    let signed = signatures
        .split(' ')
        .filter_map(|signature| signature.strip_prefix(SIGNATURE_PREFIX))
        .filter_map(|signature| STANDARD.decode(signature).ok())
        .any(|signature| {
            let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("an HMAC key");
            mac.update(format!("{id}.{timestamp}.").as_bytes());
            mac.update(body);
            mac.verify_slice(&signature).is_ok()
        });
    assert!(
        signed,
        "{point}: the message's signature {signatures:?} is not the app's HMAC-SHA256 of \
         {id}.{timestamp}.{}",
        String::from_utf8_lossy(body)
    );
}

/// The kind and sequence of each message of order `id` that `hook` received.
fn messages_of(hook: &Hook, id: &str) -> Vec<String> {
    summary(hook)
        .into_iter()
        .filter(|message| message.ends_with(id))
        .collect()
}

/// The kind, sequence, and order of each message `hook` received, in the order they came.
fn summary(hook: &Hook) -> Vec<String> {
    hook.received()
        .iter()
        .map(|(_, body)| {
            let message: Value = serde_json::from_slice(body).unwrap_or_default();
            let order = &message["data"]["order"];
            format!(
                "{} #{} of order {}",
                message["type"].as_str().unwrap_or_default(),
                order["sequence"],
                order["id"].as_str().unwrap_or_default()
            )
        })
        .collect()
}

/// The USDC balance of `app`'s payout wallet, read from anvil.
async fn usdc_balance(anvil: &Anvil, app: &App) -> U256 {
    let call = Balance::balanceOfCall { holder: app.payout };
    let answer = anvil.call(USDC, &call.abi_encode()).await;
    Balance::balanceOfCall::abi_decode_returns(&answer).expect("a balance")
}

/// anvil's block at `tag`: `latest`, `safe`, `finalized`, or a hex number.
async fn block(anvil: &Anvil, tag: &str) -> Value {
    let block = anvil.rpc("eth_getBlockByNumber", json!([tag, false])).await;
    assert!(!block.is_null(), "anvil has no block at {tag}");
    block
}

fn number(block: &Value) -> u64 {
    quantity(&block["number"])
}

fn time(block: &Value) -> u64 {
    quantity(&block["timestamp"])
}
