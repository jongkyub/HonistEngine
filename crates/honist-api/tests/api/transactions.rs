//! Every route ends its transactions before it replies, on every path: when a reply arrives, its
//! request holds no connection inside a transaction. Each request here runs with the pools'
//! release gate shut, so a transaction a route dropped without an end would still be open when
//! the reply arrives (`support::ReleaseGate`).

use std::future::Future;
use std::time::Duration;

use alloy_primitives::hex;
use alloy_signer_local::PrivateKeySigner;
use honist_api::link_page;
use honist_api::payout_page::{
    DEFAULT_PAGE_LIFETIME, MESSAGE_PATH, PROOF_PATH, start_payout_change, start_registration,
};
use honist_db::{AppId, HTTP_ROLE};
use honist_dispatch::WebhookSecretKey;
use serde_json::json;
use sqlx::AssertSqlSafe;
use uuid::Uuid;

use crate::chain::sign;
use crate::checkout_page::{order_path, receiver_path};
use crate::link_pages::{self, open};
use crate::sends::send_body;
use crate::support::{
    CHAIN, ControlledKey, ONE_USDC, TestApi, insert_token, set_contract_time, unique_address,
};

const USER: &str = "user-1";
const RECEIVER: &str = "user-2";
/// A token of a page that never existed.
const NO_PAGE: &str = "hp_0000000000000000000000000000000000000000000000000000000000000000";
const NO_LINK_PAGE: &str = "hl_0000000000000000000000000000000000000000000000000000000000000000";
/// Older than the 30 seconds within which an order is signed.
const STALE_BLOCK_AGE: Duration = Duration::from_secs(31);

/// Runs `request` with the release gate shut and fails when a backend of the API's two roles is
/// in a transaction once it has returned. Returns what `request` returned.
async fn ends_its_transactions<T>(
    api: &TestApi,
    case: &str,
    request: impl Future<Output = T>,
) -> T {
    api.db.gate.shut();
    let returned = request.await;
    let open = api.backends_in_a_transaction().await;
    api.db.gate.reopen();
    assert!(
        open.is_empty(),
        "{case}: when the reply arrived, these backends were in a transaction: {open:#?}"
    );
    returned
}

/// Each path of the routes an API key opens: refusals at the key, at the reads, and at a lookup,
/// and a created, a returned, and a read order.
#[tokio::test]
async fn every_api_key_route_ends_its_transactions_before_it_replies() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let purchase = api.purchase(USER, ONE_USDC);
    let unknown_app = format!("hk_{}_{}", Uuid::now_v7().simple(), "1".repeat(64));
    let other_digit = if app.key.ends_with('0') { '1' } else { '0' };
    let wrong_secret = format!("{}{other_digit}", &app.key[..app.key.len() - 1]);
    let other_token = {
        let mut body = purchase.clone();
        body["token"]["address"] = json!(unique_address().to_checksum(None));
        body
    };

    for (case, key, request_id, body, status) in [
        ("an unknown app", unknown_app.as_str(), "k1", &purchase, 401),
        (
            "a wrong secret",
            wrong_secret.as_str(),
            "k2",
            &purchase,
            401,
        ),
        (
            "a token not accepted",
            app.key.as_str(),
            "r1",
            &other_token,
            422,
        ),
        ("a new order", app.key.as_str(), "r2", &purchase, 201),
        ("a stored order", app.key.as_str(), "r2", &purchase, 201),
        (
            "a send to a user without a link",
            app.key.as_str(),
            "r3",
            &send_body(&api, USER, RECEIVER),
            422,
        ),
    ] {
        let reply =
            ends_its_transactions(&api, case, api.post_order(key, Some(request_id), body)).await;
        assert_eq!(reply.status, status, "{case}: {}", reply.text());
    }
    let order = api
        .post_order(&app.key, Some("r2"), &purchase)
        .await
        .order();
    let id = order["id"].as_str().expect("id");

    for (case, path, status) in [
        ("an order", format!("/v1/orders/{id}"), 200),
        ("no order", format!("/v1/orders/{}", Uuid::now_v7()), 404),
        (
            "an order id that is no UUID",
            "/v1/orders/abc".to_owned(),
            404,
        ),
        ("a user's orders", format!("/v1/users/{USER}/orders"), 200),
        (
            "a cursor that is no UUID",
            format!("/v1/users/{USER}/orders?before=abc"),
            400,
        ),
        (
            "a user id with a control character",
            "/v1/users/a%01b/orders".to_owned(),
            400,
        ),
    ] {
        let reply = ends_its_transactions(&api, case, api.get(&app.key, &path)).await;
        assert_eq!(reply.status, status, "{case}: {}", reply.text());
    }

    for (case, user, status) in [
        ("a link page", USER, 201),
        (
            "a link page for a user id with a control character",
            "a%01b",
            400,
        ),
    ] {
        let reply =
            ends_its_transactions(&api, case, link_pages::open_reply(&api, &app.key, user)).await;
        assert_eq!(reply.status, status, "{case}: {}", reply.text());
    }

    api.add_block_aged(CHAIN, STALE_BLOCK_AGE).await;
    let reply = ends_its_transactions(
        &api,
        "a stale newest block",
        api.post_order(&app.key, Some("r4"), &purchase),
    )
    .await;
    assert_eq!(reply.code(503), "chain_reader_behind");
}

/// An insert the database refuses after the signer signed: the payout wallet changed while the
/// signer worked.
#[tokio::test]
async fn an_insert_refused_after_signing_ends_its_transaction_before_the_reply() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    let purchase = api.purchase(USER, ONE_USDC);
    key.hold_next(1);
    let (refused, ()) = tokio::join!(
        api.post_order(&app.key, Some("changed"), &purchase),
        async {
            key.wait_held(1).await;
            api.set_payout(app.id, unique_address()).await;
            api.db.gate.shut();
            key.release(1);
        }
    );
    let open = api.backends_in_a_transaction().await;
    api.db.gate.reopen();
    assert_eq!(refused.code(503), "payout_wallet_changed");
    assert!(
        open.is_empty(),
        "when the reply arrived, these backends were in a transaction: {open:#?}"
    );

    // A checkout contract retired while the signer worked.
    key.hold_next(1);
    let (refused, ()) = tokio::join!(
        api.post_order(&app.key, Some("retired"), &purchase),
        async {
            key.wait_held(1).await;
            set_contract_time(&api.db, api.contract_id, "retired_at").await;
            api.db.gate.shut();
            key.release(1);
        }
    );
    let open = api.backends_in_a_transaction().await;
    api.db.gate.reopen();
    assert_eq!(refused.code(503), "no_checkout_contract");
    assert!(
        open.is_empty(),
        "when the reply arrived, these backends were in a transaction: {open:#?}"
    );
}

/// Each path of the link page's and the payout page's routes: a page that does not exist at the
/// first read, a link and a payout wallet proven, and a proven wallet refused in the write.
#[tokio::test]
async fn every_page_route_ends_its_transactions_before_it_replies() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let key = PrivateKeySigner::random();
    let address = key.address().to_checksum(None);
    let post = |path: &'static str, body: serde_json::Value| {
        api.send(
            api.post(path)
                .header("content-type", "application/json")
                .body(body.to_string()),
        )
    };
    let app_id = app.id.as_uuid().to_string();
    let signature = hex::encode_prefixed([1u8; 65]);

    for (case, path, body) in [
        (
            "a link page message for no page",
            link_page::MESSAGE_PATH,
            json!({"app_id": app_id, "page": NO_LINK_PAGE, "address": address}),
        ),
        (
            "a link page proof for no page",
            link_page::PROOF_PATH,
            json!({"app_id": app_id, "page": NO_LINK_PAGE, "address": address,
                   "signature": signature}),
        ),
        (
            "a payout page message for no page",
            MESSAGE_PATH,
            json!({"page": NO_PAGE, "address": address}),
        ),
        (
            "a payout page proof for no page",
            PROOF_PATH,
            json!({"page": NO_PAGE, "address": address, "signature": signature}),
        ),
    ] {
        let reply = ends_its_transactions(&api, case, post(path, body)).await;
        assert_eq!(reply.status, 404, "{case}: {}", reply.text());
    }

    // A link, then a link of a token's address.
    let page = open(&api, &app, USER).await;
    let text = link_pages::message(&api, &page, key.address()).await;
    let reply = ends_its_transactions(
        &api,
        "a link proof",
        link_pages::proof(
            &api,
            &page.app_id,
            &page.token,
            key.address(),
            &sign(&key, &text),
        ),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    let token_key = PrivateKeySigner::random();
    insert_token(&api.db, CHAIN, token_key.address()).await;
    let page = open(&api, &app, RECEIVER).await;
    let text = link_pages::message(&api, &page, token_key.address()).await;
    let reply = ends_its_transactions(
        &api,
        "a link proof of a token's address",
        link_pages::proof(
            &api,
            &page.app_id,
            &page.token,
            token_key.address(),
            &sign(&token_key, &text),
        ),
    )
    .await;
    assert_eq!(reply.code(422), "wallet_refused");

    // A payout wallet change, then a change to a token's address.
    for (case, key, status) in [
        ("a payout proof", &key, 200),
        ("a payout proof of a token's address", &token_key, 422),
    ] {
        let page = payout_token(&api, app.id).await;
        let message = post(
            MESSAGE_PATH,
            json!({"page": page, "address": key.address().to_checksum(None)}),
        )
        .await;
        let text = message.json()["message"]
            .as_str()
            .expect("message")
            .to_owned();
        let body = json!({
            "page": page,
            "address": key.address().to_checksum(None),
            "signature": hex::encode_prefixed(sign(key, &text)),
        });
        let reply = ends_its_transactions(&api, case, post(PROOF_PATH, body)).await;
        assert_eq!(reply.status, status, "{case}: {}", reply.text());
    }
}

/// Each path of the checkout page's two routes: an order of the app, an order that does not exist,
/// an order of another app, an order id that is no UUID, and a read the database refuses.
#[tokio::test]
async fn every_checkout_page_route_ends_its_transactions_before_it_replies() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let other = api.create_app().await;
    let purchase = api.purchase(USER, ONE_USDC);
    let order = api
        .post_order(&app.key, Some("c1"), &purchase)
        .await
        .order();
    let id = order["id"].as_str().expect("id");
    let others = api
        .post_order(&other.key, Some("c2"), &purchase)
        .await
        .order();
    let other_id = others["id"].as_str().expect("id");
    let missing = Uuid::now_v7().to_string();

    for (case, order, status) in [
        ("an order of the app", id, 200),
        ("no order", missing.as_str(), 404),
        ("an order of another app", other_id, 404),
        ("an order id that is no UUID", "abc", 404),
    ] {
        for path in [order_path(app.id, order), receiver_path(app.id, order)] {
            let case = format!("{case} at {path}");
            let reply = ends_its_transactions(&api, &case, api.send(api.get_request(&path))).await;
            assert_eq!(reply.status, status, "{case}: {}", reply.text());
        }
    }

    // The API's role may no longer read orders, so the database refuses each route's read.
    sqlx::raw_sql(AssertSqlSafe(format!(
        "REVOKE SELECT ON orders FROM {HTTP_ROLE}"
    )))
    .execute(&api.db.superuser)
    .await
    .expect("REVOKE");
    for path in [order_path(app.id, id), receiver_path(app.id, id)] {
        let case = format!("a read the database refuses at {path}");
        let reply = ends_its_transactions(&api, &case, api.send(api.get_request(&path))).await;
        assert_eq!(reply.code(500), "internal_error", "{case}");
    }
}

/// The operator's two functions end their transaction before they return: a change page for an
/// app with no row, a change page, and a registration page.
#[tokio::test]
async fn an_operator_function_ends_its_transaction_before_it_returns() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let pool = &api.db.worker_pool;
    let missing = AppId::from_uuid(Uuid::now_v7());
    let refused = ends_its_transactions(
        &api,
        "a change page for no app",
        start_payout_change(pool, &api.origin, DEFAULT_PAGE_LIFETIME, missing),
    )
    .await;
    assert!(
        refused.is_err(),
        "a change page opened for an app with no row"
    );
    let opened = ends_its_transactions(
        &api,
        "a change page",
        start_payout_change(pool, &api.origin, DEFAULT_PAGE_LIFETIME, app.id),
    )
    .await;
    assert!(opened.is_ok(), "{opened:?}");
    let key = WebhookSecretKey::from_bytes([7; 32]);
    let registered = ends_its_transactions(
        &api,
        "a registration page",
        start_registration(
            pool,
            &api.origin,
            DEFAULT_PAGE_LIFETIME,
            &key,
            "Shop",
            "https://shop.example/hook",
        ),
    )
    .await;
    assert!(registered.is_ok(), "{registered:?}");
}

/// The token of a new payout change page for `app`.
async fn payout_token(api: &TestApi, app: AppId) -> String {
    let page = start_payout_change(&api.db.worker_pool, &api.origin, DEFAULT_PAGE_LIFETIME, app)
        .await
        .expect("payout change");
    page.expose()
        .split_once('#')
        .expect("a page address has a fragment")
        .1
        .to_owned()
}
