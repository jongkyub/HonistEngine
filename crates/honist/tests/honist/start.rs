//! Starts that pass every check: the engine signs orders the checkout contract accepts, stores
//! blocks, and delivers messages; it signs for the row in use of its own chain only, and for no
//! row that did not pass its checks or that was retired since; a contract retired on chain while
//! the engine was down is marked retired at start, with an alert, and gets no new order; and
//! `honist migrate`, which every deployment runs, can run again.

use alloy_primitives::{Signature, U256};
use honist_checkout::{ChainId, OrderId};
use honist_db::Db;
use serde_json::json;
use uuid::Uuid;

use crate::support::anvil::quantity;
use crate::support::checkout::abi::ICheckout;
use crate::support::checkout::{self, hash_order_terms};
use crate::support::engine::{field, run_to_end};
use crate::support::hook::Hook;
use crate::support::proxy::{Behavior, Fault, Read};
use crate::support::{
    CHECKOUT_PAGE_BASE, Deployment, MESSAGE_BODY, SOON, USDC, post_order, post_order_on,
};

/// One USDC in base units, the amount of `post_order`.
const ONE_USDC: u64 = 1_000_000;
/// `honist run`'s `DEFAULT_ORDER_TTL`, in seconds.
const DEFAULT_ORDER_TTL_SECONDS: u64 = 15 * 60;
/// Blocks a test mines for the reader to store.
const NEW_BLOCKS: u64 = 3;
/// HTTP 201 Created: the API signed an order.
const SIGNED: u16 = 201;
/// Base's chain id: a chain the engine of these tests does not run on.
const OTHER_CHAIN: ChainId = ChainId::new(8453);

#[tokio::test]
async fn a_good_start_signs_orders_for_the_contract_reads_blocks_and_delivers_messages() {
    let mut deployment = Deployment::new().await;
    let contract = deployment.contract;
    assert!(
        deployment.add_contract(&contract, contract.code_hash).await,
        "contract add failed"
    );
    assert_eq!(deployment.rows().await, [(contract.address, true, false)]);

    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.anvil.mine(NEW_BLOCKS).await;
    deployment.wait_stored_head().await;

    let (status, order) = post_order(&address, &app, "order-1").await;
    assert_eq!(status, SIGNED, "{order}");
    assert_eq!(
        order["checkout_contract"]["address"],
        contract.address.to_checksum(None)
    );
    let id: Uuid = order["id"].as_str().expect("id").parse().expect("uuid");
    let terms = ICheckout::OrderTerms {
        orderId: OrderId::from_uuid(id).to_bytes16(),
        token: USDC,
        amount: U256::from(ONE_USDC),
        receiver: app.payout,
        deadline: order["deadline"].as_u64().expect("deadline"),
    };
    assert_eq!(order["receiver"], app.payout.to_checksum(None));
    assert_eq!(
        order["checkout_url"],
        format!("{CHECKOUT_PAGE_BASE}/{}/{id}", app.id.as_uuid())
    );
    // The deadline is the newest stored block's time plus `ORDER_TTL`, 15 minutes when unset.
    let head = deployment.anvil.head().await;
    let head_time = quantity(
        &deployment
            .anvil
            .rpc("eth_getBlockByNumber", json!([format!("{head:#x}"), false]))
            .await["timestamp"],
    );
    assert_eq!(order["deadline"], head_time + DEFAULT_ORDER_TTL_SECONDS);
    let digest = hash_order_terms(&deployment.anvil, contract.address, terms).await;
    let signature = alloy_primitives::hex::decode(order["signature"].as_str().expect("signature"))
        .expect("hex");
    let signature = Signature::from_raw(&signature).expect("signature");
    assert_eq!(
        signature
            .recover_address_from_prehash(&digest)
            .expect("recover"),
        deployment.key.address(),
        "the signature does not recover the contract's signer from its hashOrderTerms"
    );

    deployment.add_message(&app).await;
    let (headers, body) = hook.first(SOON).await;
    standardwebhooks::Webhook::new(&app.webhook_secret)
        .expect("secret")
        .verify(&body, &headers)
        .expect("the delivered message verifies with the app's webhook secret");
    assert_eq!(&body[..], MESSAGE_BODY.as_bytes());

    deployment.stop(engine).await;
}

/// Amazon RDS makes every role that logs in with IAM a member of `rds_iam`, a role that holds no
/// right. The run-time roles start in such a group however they hold the membership, and three
/// such groups deep.
#[tokio::test]
async fn run_time_roles_in_a_group_that_holds_no_right_start() {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    for (case, how) in [
        ("inherits", ""),
        ("may only SET ROLE", "WITH INHERIT FALSE, SET TRUE"),
        (
            "holds ADMIN OPTION only",
            "WITH ADMIN OPTION, INHERIT FALSE, SET FALSE",
        ),
        (
            "holds ADMIN OPTION, inherits, and may SET ROLE",
            "WITH ADMIN OPTION, INHERIT TRUE, SET TRUE",
        ),
    ] {
        eprintln!("each run-time role {case}");
        let group = deployment.db.own_role("login");
        let _group = deployment
            .db
            .change_roles(
                &format!(
                    "CREATE ROLE {group} NOLOGIN; GRANT {group} TO honist_http {how}; \
                     GRANT {group} TO honist_worker {how}"
                ),
                &format!("DROP ROLE IF EXISTS {group}"),
            )
            .await;
        let (engine, _) = deployment.start().await;
        deployment.stop(engine).await;
    }
    eprintln!("three groups deep");
    let groups = ["bottom", "middle", "top"].map(|name| deployment.db.own_role(name));
    let [bottom, middle, top] = &groups;
    let _groups = deployment
        .db
        .change_roles(
            &format!(
                "CREATE ROLE {bottom} NOLOGIN; CREATE ROLE {middle} NOLOGIN; \
                 CREATE ROLE {top} NOLOGIN; GRANT {bottom} TO {middle}; GRANT {middle} TO {top}; \
                 GRANT {top} TO honist_http; GRANT {top} TO honist_worker"
            ),
            &format!("DROP ROLE IF EXISTS {top}, {middle}, {bottom}"),
        )
        .await;
    let (engine, _) = deployment.start().await;
    deployment.stop(engine).await;
}

/// Rights the rules do not name start: a group that may use the schema and read a table, and a
/// group that can create a table but is a member of the HTTP role, not the other way round.
#[tokio::test]
async fn groups_with_rights_the_rules_do_not_name_start() {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    for (case, grants) in [
        (
            "a group of both run-time roles may use the schema and read the token rows",
            "GRANT USAGE ON SCHEMA public TO {group}; GRANT SELECT ON tokens TO {group}; \
             GRANT {group} TO honist_http; GRANT {group} TO honist_worker",
        ),
        (
            "a group that can create a table is a member of the HTTP role",
            "GRANT CREATE ON SCHEMA public TO {group}; GRANT honist_http TO {group}",
        ),
    ] {
        eprintln!("{case}");
        let group = deployment.db.own_role("group");
        let _group = deployment
            .db
            .change_roles(
                &format!(
                    "CREATE ROLE {group} NOLOGIN; {}",
                    grants.replace("{group}", &group)
                ),
                &format!("DROP OWNED BY {group}; DROP ROLE {group}"),
            )
            .await;
        let (engine, _) = deployment.start().await;
        deployment.stop(engine).await;
    }
}

#[tokio::test]
async fn a_contract_retired_on_chain_while_the_engine_was_down() {
    let mut deployment = Deployment::new().await;
    let contract = deployment.contract;
    deployment.add_row_in_use(&contract).await;
    checkout::retire(&deployment.anvil, &contract, &deployment.key).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;

    let (engine, address) = deployment.start().await;
    let alerts = engine.alerts("checkout_contract_retired");
    assert_eq!(alerts.len(), 1, "{}", engine.lines().join("\n"));
    assert_eq!(alerts[0]["level"], "ERROR");
    assert_eq!(
        field(&alerts[0], "message"),
        "checkout contract retired on chain; the row is marked retired, and order creation is \
         refused until a new row is in use"
    );
    assert_eq!(deployment.rows().await, [(contract.address, true, true)]);
    let (status, refusal) = post_order(&address, &app, "order-1").await;
    assert_eq!(status, 503, "{refusal}");
    assert_eq!(refusal["code"], "no_checkout_contract");
    deployment.stop(engine).await;

    // The next start finds no row in use, starts, alerts no more, and still refuses orders.
    let (engine, address) = deployment.start().await;
    assert!(engine.alerts("checkout_contract_retired").is_empty());
    let (status, refusal) = post_order(&address, &app, "order-2").await;
    assert_eq!(status, 503, "{refusal}");
    assert_eq!(refusal["code"], "no_checkout_contract");
    deployment.stop(engine).await;
}

#[tokio::test]
async fn a_retired_contract_gets_no_other_check() {
    let deployment = Deployment::new().await;
    let contract = deployment.contract;
    // The row's code hash is one byte off, which the code hash check would refuse; `retired()`
    // comes first and ends the checks of a retired contract.
    let mut code_hash = contract.code_hash;
    code_hash.0[0] ^= 1;
    deployment
        .add_row_in_use(&checkout::Contract {
            code_hash,
            ..contract
        })
        .await;
    checkout::retire(&deployment.anvil, &contract, &deployment.key).await;
    let (engine, _) = deployment.start().await;
    assert_eq!(engine.alerts("checkout_contract_retired").len(), 1);
    assert_eq!(deployment.rows().await, [(contract.address, true, true)]);
    deployment.stop(engine).await;
}

#[tokio::test]
async fn the_retire_at_start_marks_only_the_row_in_use() {
    let deployment = Deployment::new().await;
    let first = deployment.contract;
    deployment.add_row_in_use(&first).await;
    let next = checkout::deploy_checkout(&deployment.anvil, deployment.key.address()).await;
    deployment.add_row(&next).await;
    checkout::retire(&deployment.anvil, &first, &deployment.key).await;
    let (engine, _) = deployment.start().await;
    assert_eq!(
        deployment.rows().await,
        [(first.address, true, true), (next.address, false, false)]
    );
    deployment.stop(engine).await;
}

#[tokio::test]
async fn an_older_row_in_use_wins_over_a_newer_retired_row() {
    let mut deployment = Deployment::new().await;
    let first = deployment.contract;
    deployment.add_row_in_use(&first).await;
    let next = checkout::deploy_checkout(&deployment.anvil, deployment.key.address()).await;
    let id = deployment.add_row(&next).await;
    deployment
        .db
        .execute(&format!(
            "UPDATE checkout_contracts SET verified_at = now(), retired_at = now() WHERE id = {id}"
        ))
        .await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order(&address, &app, "order-1").await;
    assert_eq!(status, SIGNED, "{order}");
    assert_eq!(
        order["checkout_contract"]["address"],
        first.address.to_checksum(None)
    );
    deployment.stop(engine).await;
}

#[tokio::test]
async fn a_row_retired_while_the_engine_runs_gets_no_new_order() {
    let mut deployment = Deployment::new().await;
    let first = deployment.contract;
    deployment.add_row_in_use(&first).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order(&address, &app, "order-1").await;
    assert_eq!(status, SIGNED, "{order}");

    // Retired in the database only.
    deployment
        .db
        .execute("UPDATE checkout_contracts SET retired_at = now()")
        .await;
    let (status, order) = post_order(&address, &app, "order-2").await;
    assert_ne!(status, SIGNED, "{order}");

    // A row that `contract add` puts into use while the engine runs: the engine checked another.
    let next = checkout::deploy_checkout(&deployment.anvil, deployment.key.address()).await;
    assert!(deployment.add_contract(&next, next.code_hash).await);
    let (status, order) = post_order(&address, &app, "order-3").await;
    assert_ne!(status, SIGNED, "{order}");
    assert_eq!(
        deployment.rows().await,
        [(first.address, true, true), (next.address, true, false)]
    );
    deployment.stop(engine).await;
}

/// After the row in use is retired in the database, a request that repeats a stored order's
/// request id gets that order as it was signed, while the engine runs and after a start that
/// finds no row in use; a request with a new id gets `no_checkout_contract`.
#[tokio::test]
async fn a_repeated_request_gets_its_stored_order_after_the_row_is_retired() {
    let mut deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, stored) = post_order(&address, &app, "order-1").await;
    assert_eq!(status, SIGNED, "{stored}");
    deployment
        .db
        .execute("UPDATE checkout_contracts SET retired_at = now()")
        .await;
    let mut engine = Some((engine, address));
    for (when, new_id) in [
        ("while the engine runs", "order-2"),
        ("after a start with no row in use", "order-3"),
    ] {
        let (running, address) = match engine.take() {
            Some(running) => running,
            None => deployment.start().await,
        };
        let (status, repeated) = post_order(&address, &app, "order-1").await;
        assert_eq!(status, SIGNED, "{when}: {repeated}");
        assert_eq!(repeated["id"], stored["id"], "{when}");
        assert_eq!(repeated["signature"], stored["signature"], "{when}");
        let (status, refusal) = post_order(&address, &app, new_id).await;
        assert_eq!(status, 503, "{when}: {refusal}");
        assert_eq!(refusal["code"], "no_checkout_contract", "{when}");
        deployment.stop(running).await;
    }
}

#[tokio::test]
async fn a_row_a_failed_add_leaves_gets_no_order_and_stops_no_start() {
    let mut deployment = Deployment::new().await;
    let first = deployment.contract;
    deployment.add_row_in_use(&first).await;
    let next = checkout::deploy_checkout(&deployment.anvil, deployment.key.address()).await;
    // The add stops after its insert, at `retired()`, which one provider does not answer.
    deployment.secondary.fail(Read::Retired, Fault::Drop);
    assert!(!deployment.add_contract(&next, next.code_hash).await);
    deployment.secondary.set(Behavior::Pass);
    assert_eq!(
        deployment.rows().await,
        [(first.address, true, false), (next.address, false, false)]
    );

    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order(&address, &app, "order-1").await;
    assert_eq!(status, SIGNED, "{order}");
    assert_eq!(
        order["checkout_contract"]["address"],
        first.address.to_checksum(None)
    );
    deployment.stop(engine).await;

    // With the first row retired, the start goes on with no row in use and signs nothing.
    deployment
        .db
        .execute(&format!(
            "UPDATE checkout_contracts SET retired_at = now() WHERE address = '\\x{}'",
            alloy_primitives::hex::encode(first.address)
        ))
        .await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order(&address, &app, "order-2").await;
    assert_ne!(status, SIGNED, "an unchecked row is used: {order}");
    deployment.stop(engine).await;
}

#[tokio::test]
async fn rows_of_another_chain_get_no_order() {
    let mut deployment = Deployment::new().await;
    let contract = deployment.contract;
    deployment.add_row_in_use(&contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    // Another chain's token row, checkout contract row in use, and stored block.
    deployment
        .db
        .execute(&format!(
            "INSERT INTO tokens (chain_id, address, decimals) VALUES ({}, '\\x{}', 6)",
            OTHER_CHAIN.get(),
            alloy_primitives::hex::encode(USDC)
        ))
        .await;
    // The database takes a row unverified only, and puts it into use by an update.
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO checkout_contracts (chain_id, address, signer, deployed_block, code_hash) \
         VALUES ($1, $2, $3, 1, $4) RETURNING id",
    )
    .bind(Db(OTHER_CHAIN))
    .bind(Db(contract.address))
    .bind(Db(contract.signer))
    .bind(Db(contract.code_hash))
    .fetch_one(&deployment.db.superuser)
    .await
    .expect("another chain's row");
    deployment
        .db
        .execute(&format!(
            "UPDATE checkout_contracts SET verified_at = now() WHERE id = {id}"
        ))
        .await;
    deployment
        .db
        .execute(&format!(
            "INSERT INTO block_fingerprints (chain_id, number, hash, parent_hash, block_time) \
             VALUES ({}, 1, decode(repeat('11', 32), 'hex'), decode(repeat('22', 32), 'hex'), \
             1000)",
            OTHER_CHAIN.get()
        ))
        .await;

    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order_on(OTHER_CHAIN, &address, &app, "order-1").await;
    assert_ne!(status, SIGNED, "signed for another chain: {order}");
    let (status, order) = post_order(&address, &app, "order-2").await;
    assert_eq!(status, SIGNED, "{order}");
    deployment.stop(engine).await;
}

#[tokio::test]
async fn a_second_migrate_changes_nothing() {
    let deployment = Deployment::new().await;
    let snapshot = || async {
        let tokens: Vec<(i64, Vec<u8>, i16)> =
            sqlx::query_as("SELECT id, address, decimals FROM tokens ORDER BY id")
                .fetch_all(&deployment.db.superuser)
                .await
                .expect("tokens");
        let history: Vec<(i64, Vec<u8>, bool)> = sqlx::query_as(
            "SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(&deployment.db.superuser)
        .await
        .expect("history");
        (tokens, history)
    };
    let before = snapshot().await;
    let (status, migrate) = run_to_end(&["migrate"], deployment.env()).await;
    deployment.markers.assert_absent(&migrate);
    assert!(status.success(), "{}", migrate.lines().join("\n"));
    assert_eq!(snapshot().await, before);
}

#[tokio::test]
async fn the_worker_role_may_only_read_the_migration_history() {
    let deployment = Deployment::new().await;
    for privilege in ["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE"] {
        for role in [honist_db::WORKER_ROLE, honist_db::HTTP_ROLE] {
            let has: bool =
                sqlx::query_scalar("SELECT has_table_privilege($1, '_sqlx_migrations', $2)")
                    .bind(role)
                    .bind(privilege)
                    .fetch_one(&deployment.db.superuser)
                    .await
                    .expect("privilege");
            let expected = privilege == "SELECT" && role == honist_db::WORKER_ROLE;
            assert_eq!(has, expected, "{role} {privilege}");
        }
    }
}
