//! What `POST /v1/orders` refuses, with which status and code, and that a refused request stores
//! nothing; and the JSON refusal for a path no route has and a method a route does not take.

use alloy_primitives::Address;
use honist_api::new_api_key;
use honist_checkout::{ChainId, CheckoutDeployment};
use reqwest::Method;
use serde_json::{Value, json};

use crate::support::{
    CHAIN, ControlledKey, DEPLOYMENT, KEY_FAILURE, ONE_USDC, ORDER_LIFETIME_SECONDS, OTHER_CHAIN,
    OTHER_SIGNER, OTHER_SIGNER_KEY, SIGNER, SIGNER_KEY, TestApi, TestApp, UINT256_MAX,
    insert_contract, insert_token, logs, set_contract_time, unique_address, verified_digest,
};

const USER: &str = "user-1";

/// The longest body `POST /v1/orders` reads: 16 KiB.
const BODY_LIMIT: usize = 16 * 1024;

/// One more than 2^256 - 1.
const TWO_TO_THE_256: &str =
    "115792089237316195423570985008687907853269984665640564039457584007913129639936";

async fn refused(
    api: &TestApi,
    app: &TestApp,
    request_id: &str,
    body: &Value,
    status: u16,
) -> String {
    let before = api.order_count().await;
    let reply = api.post_order(&app.key, Some(request_id), body).await;
    let code = reply.code(status);
    assert_eq!(api.order_count().await, before, "{body} stored an order");
    code
}

#[tokio::test]
async fn an_amount_that_is_not_a_plain_integer_from_1_to_the_uint256_maximum_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    for (n, amount) in [
        json!("0"),
        json!("-1"),
        json!("1.5"),
        json!("1.0"),
        json!("1e6"),
        json!("1E6"),
        json!(" 1"),
        json!("1 "),
        json!("1 000"),
        json!("+1"),
        json!("0x10"),
        json!("01"),
        json!(""),
        json!(TWO_TO_THE_256),
        json!(format!("{UINT256_MAX}0")),
        json!(1_000_000),
        json!(1.5),
        Value::Null,
    ]
    .into_iter()
    .enumerate()
    {
        let mut body = api.purchase(USER, ONE_USDC);
        body["amount"] = amount.clone();
        assert_eq!(
            refused(&api, &app, &format!("amount-{n}"), &body, 400).await,
            "invalid_amount",
            "{amount}"
        );
    }
    let largest = api
        .post_order(&app.key, Some("largest"), &api.purchase(USER, UINT256_MAX))
        .await
        .order();
    assert_eq!(largest["amount"], UINT256_MAX);
    let smallest = api
        .post_order(&app.key, Some("smallest"), &api.purchase(USER, "1"))
        .await
        .order();
    assert_eq!(smallest["amount"], "1");
}

#[tokio::test]
async fn a_missing_empty_or_malformed_request_id_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let body = api.purchase(USER, ONE_USDC);
    let send = |headers: Vec<&'static str>| {
        let mut request = api
            .post("/v1/orders")
            .bearer_auth(&app.key)
            .body(serde_json::to_vec(&body).unwrap());
        for value in headers {
            request = request.header("idempotency-key", value);
        }
        api.send(request)
    };
    let too_long: &'static str = "x".repeat(256).leak();
    for (headers, code) in [
        (vec![], "missing_request_id"),
        (vec![""], "missing_request_id"),
        (vec!["\"\""], "missing_request_id"),
        (vec!["a", "b"], "invalid_request_id"),
        (vec![too_long], "invalid_request_id"),
        (vec!["\"unclosed"], "invalid_request_id"),
        (vec!["\"bad \\n escape\""], "invalid_request_id"),
        (vec!["tab\there"], "invalid_request_id"),
    ] {
        let reply = send(headers.clone()).await;
        assert_eq!(reply.code(400), code, "{headers:?}");
    }
    assert_eq!(api.order_count().await, 0);
    let longest: &'static str = "x".repeat(255).leak();
    let order = send(vec![longest]).await.order();
    assert_eq!(order["request_id"], longest);
}

#[tokio::test]
async fn a_token_the_engine_does_not_accept_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let elsewhere = unique_address();
    insert_token(&api.db, OTHER_CHAIN, elsewhere).await;
    for (n, (chain, address)) in [
        // Unknown on the chain of the accepted token.
        (CHAIN.get(), unique_address()),
        // The accepted token's address on another chain.
        (OTHER_CHAIN.get() + 1, api.token),
        (OTHER_CHAIN.get(), api.token),
        // Another chain's token on the accepted token's chain.
        (CHAIN.get(), elsewhere),
        (u64::MAX, api.token),
        (CHAIN.get(), Address::ZERO),
    ]
    .into_iter()
    .enumerate()
    {
        let body = json!({
            "user_id": USER,
            "token": {"chain_id": chain, "address": address.to_checksum(None)},
            "amount": ONE_USDC,
        });
        assert_eq!(
            refused(&api, &app, &format!("token-{n}"), &body, 422).await,
            "token_not_accepted",
            "{body}"
        );
    }
}

#[tokio::test]
async fn a_body_that_is_not_a_purchase_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let token = json!({"chain_id": CHAIN.get(), "address": api.token.to_checksum(None)});
    for (n, (body, code)) in [
        (json!("not an object"), "invalid_body"),
        (json!({"token": token, "amount": ONE_USDC}), "invalid_body"),
        (json!({"user_id": USER, "amount": ONE_USDC}), "invalid_body"),
        (json!({"user_id": USER, "token": token}), "invalid_body"),
        (
            json!({"user_id": USER, "token": token, "amount": ONE_USDC, "receiver": unique_address()}),
            "invalid_body",
        ),
        // A user-to-user send, which V1 does not have, is never taken for a purchase.
        (
            json!({"kind": "send", "user_id": USER, "receiving_user_id": "user-2", "token": token, "amount": ONE_USDC}),
            "invalid_body",
        ),
        (
            json!({"user_id": USER, "token": {"chain_id": CHAIN.get(), "address": api.token, "decimals": 6}, "amount": ONE_USDC}),
            "invalid_body",
        ),
        (
            json!({"user_id": USER, "token": {"chain_id": CHAIN.get(), "address": "0x1234"}, "amount": ONE_USDC}),
            "invalid_body",
        ),
        (
            json!({"user_id": USER, "token": {"chain_id": "31337", "address": api.token}, "amount": ONE_USDC}),
            "invalid_body",
        ),
        (
            json!({"user_id": USER, "token": {"chain_id": -1, "address": api.token}, "amount": ONE_USDC}),
            "invalid_body",
        ),
        (json!({"user_id": "", "token": token, "amount": ONE_USDC}), "invalid_user_id"),
        (json!({"user_id": "a\u{0}b", "token": token, "amount": ONE_USDC}), "invalid_user_id"),
        (json!({"user_id": "x".repeat(256), "token": token, "amount": ONE_USDC}), "invalid_user_id"),
        // 86 characters of three bytes each: the limit of 255 counts bytes.
        (json!({"user_id": "가".repeat(86), "token": token, "amount": ONE_USDC}), "invalid_user_id"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(refused(&api, &app, &format!("body-{n}"), &body, 400).await, code, "{body}");
    }
    let reply = api
        .send(
            api.post("/v1/orders")
                .bearer_auth(&app.key)
                .header("idempotency-key", "not-json")
                .body("{\"user_id\": "),
        )
        .await;
    assert_eq!(reply.code(400), "invalid_body");
    assert_eq!(api.order_count().await, 0);
}

/// The engine cannot create an order now: 503, and nothing stored.
#[tokio::test]
async fn no_contract_in_use_on_the_tokens_chain_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let token = unique_address();
    insert_token(&api.db, OTHER_CHAIN, token).await;
    api.add_block(OTHER_CHAIN, 1).await;
    // A contract row on that chain that is not verified is not in use.
    insert_contract(&api.db, OTHER_CHAIN, unique_address(), SIGNER).await;
    let body = json!({
        "user_id": USER,
        "token": {"chain_id": OTHER_CHAIN.get(), "address": token.to_checksum(None)},
        "amount": ONE_USDC,
    });
    assert_eq!(
        refused(&api, &app, "r", &body, 503).await,
        "no_checkout_contract"
    );
}

#[tokio::test]
async fn a_retired_contract_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    set_contract_time(&api.db, api.contract_id, "retired_at").await;
    let body = api.purchase(USER, ONE_USDC);
    assert_eq!(
        refused(&api, &app, "r", &body, 503).await,
        "no_checkout_contract"
    );
}

#[tokio::test]
async fn no_stored_block_of_the_tokens_chain_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    sqlx::query("DELETE FROM block_fingerprints WHERE chain_id = $1")
        .bind(honist_db::Db(CHAIN))
        .execute(&api.db.worker)
        .await
        .unwrap();
    // Another chain's block does not count.
    api.add_block(OTHER_CHAIN, 1).await;
    let body = api.purchase(USER, ONE_USDC);
    assert_eq!(refused(&api, &app, "r", &body, 503).await, "no_block");
}

/// The signer's deployment differs from the contract row in use in one field: its chain, its
/// address, or its signer.
#[tokio::test]
async fn a_signer_for_another_deployment_is_refused() {
    for (key, deployment) in [
        (
            SIGNER_KEY,
            CheckoutDeployment {
                chain_id: ChainId::new(OTHER_CHAIN.get()),
                ..DEPLOYMENT
            },
        ),
        (
            SIGNER_KEY,
            CheckoutDeployment {
                contract: unique_address(),
                ..DEPLOYMENT
            },
        ),
        (
            OTHER_SIGNER_KEY,
            CheckoutDeployment {
                signer: OTHER_SIGNER,
                ..DEPLOYMENT
            },
        ),
    ] {
        let api = TestApi::with_signer(key, deployment).await;
        let app = api.create_app().await;
        assert_ne!(deployment, DEPLOYMENT);
        let body = api.purchase(USER, ONE_USDC);
        assert_eq!(
            refused(&api, &app, "r", &body, 503).await,
            "signer_not_for_contract",
            "{deployment:?}"
        );
    }
}

/// A signing key that gives no signature: 503, nothing stored, and the same request id creates
/// the order once the key signs again.
#[tokio::test]
async fn a_signing_key_that_gives_no_signature_is_refused() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    let body = api.purchase(USER, ONE_USDC);
    key.set_failing(true);
    assert_eq!(refused(&api, &app, "r", &body, 503).await, "signer_failed");
    assert!(logs().contains(KEY_FAILURE));

    key.set_failing(false);
    let order = api.post_order(&app.key, Some("r"), &body).await.order();
    verified_digest(&order);
}

/// A deadline is a uint64. A newest block time that leaves the order lifetime exactly room below
/// 2^64 - 1 gives that deadline, and one second later gives no signature and no row.
#[tokio::test]
async fn a_deadline_above_the_uint64_maximum_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    sqlx::query("DELETE FROM block_fingerprints WHERE chain_id = $1")
        .bind(honist_db::Db(CHAIN))
        .execute(&api.db.worker)
        .await
        .unwrap();
    let body = api.purchase(USER, ONE_USDC);
    let at_the_top = u64::MAX - ORDER_LIFETIME_SECONDS;
    api.add_block(CHAIN, at_the_top).await;
    let order = api.post_order(&app.key, Some("top"), &body).await.order();
    assert_eq!(order["deadline"], u64::MAX);
    verified_digest(&order);

    api.add_block(CHAIN, at_the_top + 1).await;
    assert_eq!(
        refused(&api, &app, "over", &body, 500).await,
        "internal_error"
    );
}

/// The body limit counts bytes also when the body comes in chunks, with no length announced: a
/// purchase padded with spaces to exactly the limit is created, and one byte more gets the JSON
/// refusal and stores nothing. A head that announces more than the limit is refused before any of
/// its body is sent.
#[tokio::test]
async fn a_chunked_body_over_the_limit_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let padded = |len: usize| {
        let mut body = serde_json::to_vec(&api.purchase(USER, ONE_USDC)).unwrap();
        body.resize(len, b' ');
        body
    };
    let head = |request_id: &str| {
        format!(
            "POST /v1/orders HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\
             Authorization: Bearer {}\r\nIdempotency-Key: {request_id}\r\n\
             Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
            app.key
        )
    };
    let over = api
        .send_chunked(&head("over"), &padded(BODY_LIMIT + 1))
        .await;
    assert_eq!(over.code(413), "body_too_large");
    let announced = format!(
        "POST /v1/orders HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\
         Authorization: Bearer {}\r\nIdempotency-Key: announced\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        app.key,
        BODY_LIMIT + 1
    );
    assert_eq!(
        api.send_head_only(&announced).await.code(413),
        "body_too_large"
    );
    assert_eq!(api.order_count().await, 0);
    let at_the_limit = api.send_chunked(&head("at"), &padded(BODY_LIMIT)).await;
    verified_digest(&at_the_limit.order());
}

/// The body limit counts bytes: a purchase padded with spaces to exactly the limit is created,
/// and one byte more gets the JSON refusal and stores nothing.
#[tokio::test]
async fn a_body_over_the_limit_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let padded = |len: usize| {
        let mut body = serde_json::to_vec(&api.purchase(USER, ONE_USDC)).unwrap();
        body.resize(len, b' ');
        body
    };
    let send = |request_id: &'static str, body: Vec<u8>| {
        api.send(
            api.post("/v1/orders")
                .bearer_auth(&app.key)
                .header("idempotency-key", request_id)
                .body(body),
        )
    };
    let over = send("over", padded(BODY_LIMIT + 1)).await;
    assert_eq!(over.code(413), "body_too_large");
    assert_eq!(api.order_count().await, 0);
    let at_the_limit = send("at", padded(BODY_LIMIT)).await.order();
    verified_digest(&at_the_limit);
}

/// A body that ends before the length its head announced is a malformed request, not a body over
/// the limit: 400, and nothing stored.
#[tokio::test]
async fn a_body_cut_off_before_its_announced_length_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let body = serde_json::to_vec(&api.purchase(USER, ONE_USDC)).unwrap();
    let mut request = api
        .send_head(&TestApi::purchase_head(&app.key, "cut", body.len()))
        .await;
    request.wait_continue().await;
    request.send(&body[..body.len() / 2]).await;
    request.end_body().await;
    assert_eq!(request.reply().await.code(400), "invalid_body");
    assert_eq!(api.order_count().await, 0);
}

/// The API key is checked in full before the body is read: a request with no key, and one with a
/// key in the form `new_api_key` writes for a real app but with another secret, each announcing a
/// body over the limit, gets 401 before it sends a byte of that body.
#[tokio::test]
async fn a_request_without_a_valid_key_is_refused_before_its_body_is_read() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let (wrong_secret, _) = new_api_key(app.id).expect("random source");
    for (case, authorization) in [
        ("no key", String::new()),
        (
            "a wrong secret",
            format!("Authorization: Bearer {}\r\n", wrong_secret.expose()),
        ),
    ] {
        let head = format!(
            "POST /v1/orders HTTP/1.1\r\nHost: test\r\nConnection: close\r\n{authorization}\
             Idempotency-Key: unread\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n",
            BODY_LIMIT + 1
        );
        let reply = api.send_head_only(&head).await;
        assert_eq!(reply.code(401), "unauthorized", "{case}");
    }
    assert_eq!(api.order_count().await, 0);
}

/// A path no route has, and a route's path with a method that route does not take, get the JSON
/// refusal.
#[tokio::test]
async fn an_unknown_path_or_method_gets_a_json_refusal() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let order = api
        .post_order(&app.key, Some("r"), &api.purchase(USER, ONE_USDC))
        .await
        .order();
    let order_path = format!("/v1/orders/{}", order["id"].as_str().unwrap());
    for (method, path) in [
        (Method::GET, "/"),
        (Method::GET, "/v1/order"),
        (Method::POST, "/v2/orders"),
        (Method::GET, "/v1/users/user-1/orders/extra"),
    ] {
        let reply = api
            .send(api.request(method.clone(), path).bearer_auth(&app.key))
            .await;
        assert_eq!(reply.code(404), "not_found", "{method} {path}");
    }
    for (method, path) in [
        (Method::GET, "/v1/orders"),
        (Method::PUT, "/v1/orders"),
        (Method::POST, order_path.as_str()),
        (Method::DELETE, order_path.as_str()),
        (Method::POST, "/v1/users/user-1/orders"),
    ] {
        let reply = api
            .send(api.request(method.clone(), path).bearer_auth(&app.key))
            .await;
        assert_eq!(reply.code(405), "method_not_allowed", "{method} {path}");
    }
}
