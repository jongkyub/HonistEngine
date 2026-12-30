//! `POST /v1/orders`: the reply's terms are the stored terms, signed by the deployment's signer,
//! with a deadline counted from the newest stored block; a request id makes at most one order;
//! and no signature leaves without a committed row.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alloy_primitives::{Address, U256, address, hex};
use futures_util::future::join_all;
use honist_checkout::{Amount, CheckoutDeployment, Deadline};
use honist_db::Db;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::support::{
    CHAIN, CHECKOUT_PAGE, CONTRACT, ControlledKey, DEPLOYMENT, FIRST_BLOCK, HTTP_CONNECTIONS,
    LONGEST_ID, ONE_USDC, ORDER_LIFETIME_SECONDS, OTHER_CHAIN, Reply, SIGNER, SIGNER_KEY, TestApi,
    TestApp, address_of, insert_contract, insert_token, logs, set_contract_time, unique_address,
    verified_digest,
};

const USER: &str = "user-1";
/// The ages of two blocks stored after the first, by the database's clock: both under the
/// 30 seconds within which an order is signed.
const OLDER_BLOCK_AGE: Duration = Duration::from_secs(25);
const NEWEST_BLOCK_AGE: Duration = Duration::from_secs(20);

/// What a 201 carries, field by field, and that the row holds the same terms and signature.
#[tokio::test]
async fn a_new_order_replies_its_stored_terms_signed_by_the_deployments_signer() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let reply = api
        .post_order(&app.key, Some("order-17"), &api.purchase(USER, ONE_USDC))
        .await;
    let order = reply.order();
    let id = order["id"].as_str().expect("id").to_owned();

    assert_eq!(uuid::Uuid::parse_str(&id).unwrap().get_version_num(), 7);
    assert_eq!(order["user_id"], USER);
    assert_eq!(order["token"]["chain_id"], CHAIN.get());
    assert_eq!(address_of(&order["token"]["address"]), api.token);
    assert_eq!(order["amount"], ONE_USDC);
    assert_eq!(address_of(&order["receiver"]), app.payout);
    assert_eq!(
        order["deadline"],
        api.first_block_time + ORDER_LIFETIME_SECONDS
    );
    assert_eq!(order["status"], "waiting");
    assert_eq!(order["request_id"], "order-17");
    assert_eq!(order["checkout_contract"]["chain_id"], CHAIN.get());
    assert_eq!(address_of(&order["checkout_contract"]["address"]), CONTRACT);
    assert_eq!(
        order["checkout_url"],
        format!("{CHECKOUT_PAGE}{}/{id}", app.id.as_uuid())
    );
    assert_eq!(order["payer"], Value::Null);
    assert!(order["created_at"].as_i64().expect("created_at") > 0);

    let digest = verified_digest(&order);
    let stored = api.stored(&id).await;
    assert_eq!(stored.terms_digest, digest);
    assert_eq!(order["signature"], hex::encode_prefixed(&stored.signature));
    assert_eq!(stored.app, app.id);
    assert_eq!(stored.user_id, USER);
    assert_eq!(stored.receiver, app.payout);
    assert_eq!(
        stored.amount,
        Amount::new(U256::from_str_radix(ONE_USDC, 10).unwrap()).unwrap()
    );
    assert_eq!(
        stored.deadline,
        Deadline::from_unix_seconds(api.first_block_time + ORDER_LIFETIME_SECONDS)
    );
    assert_eq!(stored.request_id, "order-17");
    assert_eq!(stored.created_block, FIRST_BLOCK);
    assert_eq!(stored.contract_id, api.contract_id);
    assert_eq!(stored.token_id, api.token_id);
    assert_eq!(api.order_count().await, 1);
}

/// The deadline is the time of the chain's newest stored block plus the order lifetime, and the
/// order's created block is that block, whatever the server clock or another chain's blocks say.
#[tokio::test]
async fn the_deadline_counts_from_the_newest_stored_block_of_the_tokens_chain() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    api.add_block_aged(CHAIN, OLDER_BLOCK_AGE).await;
    let (newest, newer_time) = api.add_block_aged(CHAIN, NEWEST_BLOCK_AGE).await;
    // Another chain's blocks: more of them, with higher numbers and later times.
    for step in 1..=5 {
        api.add_block(OTHER_CHAIN, newer_time + 1_000 * step).await;
    }

    let order = api
        .post_order(&app.key, Some("r1"), &api.purchase(USER, ONE_USDC))
        .await
        .order();
    let deadline = order["deadline"].as_u64().expect("deadline");
    assert_eq!(deadline, newer_time + ORDER_LIFETIME_SECONDS);
    // The newest block is `NEWEST_BLOCK_AGE` old, so a deadline counted from the server clock
    // would be at least that much later.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(
        deadline + NEWEST_BLOCK_AGE.as_secs() <= now + ORDER_LIFETIME_SECONDS,
        "{deadline} is not counted from the block {} s old",
        NEWEST_BLOCK_AGE.as_secs()
    );
    verified_digest(&order);
    let stored = api.stored(order["id"].as_str().unwrap()).await;
    assert_eq!(stored.created_block, newest);
    assert_eq!(
        stored.deadline,
        Deadline::from_unix_seconds(newer_time + ORDER_LIFETIME_SECONDS)
    );
}

/// A retry returns the stored order byte for byte, even after newer blocks are stored and the
/// checkout contract retires, and with other JSON spacing, key order, address case, and the
/// draft's quoted form of the request id.
#[tokio::test]
async fn a_retried_request_returns_the_same_order_byte_for_byte() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let first = api
        .post_order(&app.key, Some("retry-me"), &api.purchase(USER, ONE_USDC))
        .await;
    let order = first.order();
    verified_digest(&order);

    api.add_block(CHAIN, api.first_block_time + 60).await;
    let again = api
        .post_order(&app.key, Some("retry-me"), &api.purchase(USER, ONE_USDC))
        .await;
    assert_eq!(again, first);

    // Other spacing, other key order, the token address in lower case, the id in quotes.
    let respelled = format!(
        "{{ \"amount\" : \"{ONE_USDC}\",\n  \"token\": {{\"address\": \"{}\", \"chain_id\": {}}},\
         \"user_id\":\"{USER}\" }}",
        api.token.to_string().to_lowercase(),
        CHAIN.get()
    );
    let quoted = api
        .send(
            api.post("/v1/orders")
                .bearer_auth(&app.key)
                .header("idempotency-key", "\"retry-me\"")
                .body(respelled),
        )
        .await;
    assert_eq!(quoted, first);

    set_contract_time(&api.db, api.contract_id, "retired_at").await;
    let after_retire = api
        .post_order(&app.key, Some("retry-me"), &api.purchase(USER, ONE_USDC))
        .await;
    assert_eq!(after_retire, first);
    assert_eq!(api.order_count().await, 1);
}

/// A request id used again with any one field changed is refused, and the stored order stays as
/// it was. Each field counts in full: the case of the user id, the high bits of the chain id and
/// of the amount, and the last byte of the token address.
#[tokio::test]
async fn a_request_id_reused_for_another_request_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let other_token = unique_address();
    insert_token(&api.db, OTHER_CHAIN, other_token).await;
    let original = api.purchase(USER, ONE_USDC);
    let first = api.post_order(&app.key, Some("once"), &original).await;
    let order = first.order();
    let id = order["id"].as_str().unwrap().to_owned();
    let stored = api.stored(&id).await;

    let token = |chain: u64, address: String| json!({"chain_id": chain, "address": address});
    let one_usdc = U256::from_str_radix(ONE_USDC, 10).unwrap();
    let mut last_byte_changed = api.token;
    last_byte_changed.0[Address::len_bytes() - 1] ^= 1;
    let mut changed = Vec::new();
    for (field, value) in [
        ("user_id", json!("user-2")),
        ("user_id", json!(USER.to_uppercase())),
        ("amount", json!("1000001")),
        // The same low 128 bits.
        (
            "amount",
            json!((one_usdc + (U256::ONE << 128_usize)).to_string()),
        ),
        (
            "token",
            token(OTHER_CHAIN.get(), api.token.to_checksum(None)),
        ),
        // The same low 32 bits.
        (
            "token",
            token(CHAIN.get() + (1 << 32), api.token.to_checksum(None)),
        ),
        ("token", token(CHAIN.get(), other_token.to_checksum(None))),
        (
            "token",
            token(CHAIN.get(), last_byte_changed.to_checksum(None)),
        ),
        (
            "token",
            token(OTHER_CHAIN.get(), other_token.to_checksum(None)),
        ),
    ] {
        let mut body = original.clone();
        body[field] = value;
        changed.push(body);
    }
    for body in changed {
        let reply = api.post_order(&app.key, Some("once"), &body).await;
        assert_eq!(reply.code(422), "request_id_reused", "{body}");
    }
    assert_eq!(api.stored(&id).await, stored);
    assert_eq!(
        api.post_order(&app.key, Some("once"), &original).await,
        first
    );
    assert_eq!(api.order_count().await, 1);
}

/// Fifty requests with one request id sent at once create one order, and all fifty get it. A
/// request that arrives while the first is still in flight waits for the first insert, so none
/// gets a 409.
#[tokio::test]
async fn fifty_requests_with_one_request_id_at_the_same_moment_create_one_order() {
    const REQUESTS: usize = 50;
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let body = api.purchase(USER, ONE_USDC);
    // join_all polls every request on this task, so all fifty are in flight at once.
    let replies: Vec<Reply> =
        join_all((0..REQUESTS).map(|_| api.post_order(&app.key, Some("burst"), &body))).await;
    let first = replies[0].clone();
    verified_digest(&first.order());
    for reply in &replies {
        assert_eq!(*reply, first);
    }
    assert_eq!(api.order_count().await, 1);
}

const REFUSED_INSERT: &str = "the test refuses this insert";
const REFUSED_COMMIT: &str = "the test refuses this commit";

/// No signature leaves the engine without a stored row: when the insert or the commit fails, the
/// reply carries no signature and no database text, and no order is stored. The same request id
/// then creates the order once the database accepts it.
#[tokio::test]
async fn no_signature_leaves_when_the_insert_or_the_commit_fails() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let body = api.purchase(USER, ONE_USDC);

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION test_refuse() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION '{REFUSED_INSERT}'; END $$; \
         CREATE TRIGGER test_refuse_insert BEFORE INSERT ON orders \
             FOR EACH ROW EXECUTE FUNCTION test_refuse();"
    )))
    .execute(&api.db.superuser)
    .await
    .expect("refusing trigger");
    let refused = api.post_order(&app.key, Some("guarded"), &body).await;
    assert_eq!(refused.code(500), "internal_error");
    assert!(
        !refused.text().contains(REFUSED_INSERT),
        "{}",
        refused.text()
    );
    assert_eq!(api.order_count().await, 0);
    // The cause goes to the operator's log instead.
    assert!(logs().contains(REFUSED_INSERT));

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER test_refuse_insert ON orders; \
         CREATE FUNCTION test_refuse_commit() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION '{REFUSED_COMMIT}'; END $$; \
         CREATE CONSTRAINT TRIGGER test_refuse_commit AFTER INSERT ON orders \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION test_refuse_commit();"
    )))
    .execute(&api.db.superuser)
    .await
    .expect("trigger that refuses the commit");
    let refused = api.post_order(&app.key, Some("guarded"), &body).await;
    assert_eq!(refused.code(500), "internal_error");
    assert!(
        !refused.text().contains(REFUSED_COMMIT),
        "{}",
        refused.text()
    );
    assert_eq!(api.order_count().await, 0);
    assert!(logs().contains(REFUSED_COMMIT));

    sqlx::raw_sql("DROP TRIGGER test_refuse_commit ON orders")
        .execute(&api.db.superuser)
        .await
        .expect("drop trigger");
    let order = api
        .post_order(&app.key, Some("guarded"), &body)
        .await
        .order();
    verified_digest(&order);
    assert_eq!(api.order_count().await, 1);
}

/// A receiver that is any checkout contract's or any token's address is refused, whatever its
/// chain and whether the contract is in use, and nothing is stored or signed into the reply.
#[tokio::test]
async fn an_order_never_pays_a_checkout_contract_or_a_token() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    // Not verified, on the token's chain.
    insert_contract(&api.db, CHAIN, unique_address(), SIGNER).await;
    let retired = insert_contract(&api.db, OTHER_CHAIN, unique_address(), SIGNER).await;
    set_contract_time(&api.db, retired, "verified_at").await;
    set_contract_time(&api.db, retired, "retired_at").await;
    let in_use_elsewhere = insert_contract(&api.db, OTHER_CHAIN, unique_address(), SIGNER).await;
    set_contract_time(&api.db, in_use_elsewhere, "verified_at").await;
    insert_token(&api.db, OTHER_CHAIN, unique_address()).await;
    insert_token(&api.db, CHAIN, unique_address()).await;

    let engine_addresses: Vec<Address> = sqlx::query_scalar::<_, Db<Address>>(
        "SELECT address FROM checkout_contracts UNION ALL SELECT address FROM tokens",
    )
    .fetch_all(&api.db.superuser)
    .await
    .unwrap()
    .into_iter()
    .map(|address| address.0)
    .collect();
    // Five checkout contracts and five tokens, `TestApi`'s rows included.
    assert_eq!(engine_addresses.len(), 10);
    for (n, address) in engine_addresses.iter().enumerate() {
        api.set_payout(app.id, *address).await;
        let reply = api
            .post_order(
                &app.key,
                Some(&format!("to-{n}")),
                &api.purchase(USER, ONE_USDC),
            )
            .await;
        assert_eq!(reply.code(422), "receiver_refused", "{address}");
        assert_eq!(api.order_count().await, 0, "{address}");
    }

    api.set_payout(app.id, app.payout).await;
    let order = api
        .post_order(&app.key, Some("to-wallet"), &api.purchase(USER, ONE_USDC))
        .await
        .order();
    assert_eq!(address_of(&order["receiver"]), app.payout);
}

/// The checkout contract that replaces a retired one on the token's chain. Its address sorts
/// above `CONTRACT` and its row comes after `CONTRACT`'s, so a scan of the table in either row
/// order or address order meets the retired contract first.
const NEXT_CONTRACT: Address = address!("ff00000000000000000000000000000000000001");

/// After a rotation, an order is signed for the contract in use, never for the retired one
/// before it.
#[tokio::test]
async fn an_order_is_signed_for_the_contract_that_replaced_a_retired_one() {
    let deployment = CheckoutDeployment {
        contract: NEXT_CONTRACT,
        ..DEPLOYMENT
    };
    let api = TestApi::with_signer(SIGNER_KEY, deployment).await;
    let app = api.create_app().await;
    set_contract_time(&api.db, api.contract_id, "retired_at").await;
    let next = insert_contract(&api.db, CHAIN, NEXT_CONTRACT, SIGNER).await;
    set_contract_time(&api.db, next, "verified_at").await;

    let order = api
        .post_order(&app.key, Some("after"), &api.purchase(USER, ONE_USDC))
        .await
        .order();
    assert_eq!(
        address_of(&order["checkout_contract"]["address"]),
        NEXT_CONTRACT
    );
    verified_digest(&order);
    let stored = api.stored(order["id"].as_str().unwrap()).await;
    assert_eq!(stored.contract_id, next);
}

/// A payout wallet change between the API's reads and its insert is no fault of the app's
/// request: the reply is 503 with no signature, nothing is stored, and the same request sent
/// again pays the new wallet.
#[tokio::test]
async fn a_payout_wallet_change_while_the_order_is_signed_asks_for_the_same_request_again() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    let body = api.purchase(USER, ONE_USDC);
    let new_wallet = unique_address();

    key.hold_next(1);
    let (refused, ()) = tokio::join!(api.post_order(&app.key, Some("moved"), &body), async {
        key.wait_held(1).await;
        api.set_payout(app.id, new_wallet).await;
        key.release(1);
    });
    assert_eq!(refused.code(503), "payout_wallet_changed");
    assert_eq!(api.order_count().await, 0);

    let order = api.post_order(&app.key, Some("moved"), &body).await.order();
    assert_eq!(address_of(&order["receiver"]), new_wallet);
    verified_digest(&order);
    assert_eq!(api.order_count().await, 1);
}

/// The insert's transaction commits with `synchronous_commit` on, though every session on the
/// test database starts with it off: the row is on disk before the reply carries its signature.
/// A deferred trigger records the setting at the commit itself. The setting ends with that
/// transaction, so every connection of the pool still has the database's own afterwards.
#[tokio::test]
async fn the_order_row_reaches_the_disk_before_its_signature_leaves() {
    const ORDERS: usize = 20;
    let api = TestApi::new().await;
    let app = api.create_app().await;
    assert_eq!(
        pooled_commit_settings(&api, &app).await,
        ["off"; HTTP_CONNECTIONS as usize]
    );

    sqlx::raw_sql(
        "CREATE TABLE test_commit_settings (setting text NOT NULL); \
         CREATE FUNCTION test_record_commit_setting() RETURNS trigger \
             LANGUAGE plpgsql SECURITY DEFINER AS $$ \
         BEGIN \
             INSERT INTO test_commit_settings VALUES (current_setting('synchronous_commit')); \
             RETURN NULL; \
         END $$; \
         CREATE CONSTRAINT TRIGGER test_record_commit_setting AFTER INSERT ON orders \
             DEFERRABLE INITIALLY DEFERRED \
             FOR EACH ROW EXECUTE FUNCTION test_record_commit_setting();",
    )
    .execute(&mut api.db.owner().await)
    .await
    .expect("recording trigger");

    // join_all polls every request on this task, so they run at once on many connections.
    let body = api.purchase(USER, ONE_USDC);
    let ids: Vec<String> = (0..ORDERS).map(|n| format!("durable-{n}")).collect();
    let replies: Vec<Reply> = join_all(
        ids.iter()
            .map(|id| api.post_order(&app.key, Some(id), &body)),
    )
    .await;
    for reply in &replies {
        verified_digest(&reply.order());
    }
    let recorded: Vec<String> = sqlx::query_scalar("SELECT setting FROM test_commit_settings")
        .fetch_all(&api.db.superuser)
        .await
        .expect("recorded settings");
    assert_eq!(recorded, ["on"; ORDERS]);
    assert_eq!(
        pooled_commit_settings(&api, &app).await,
        ["off"; HTTP_CONNECTIONS as usize]
    );
}

/// `synchronous_commit` on every connection of the HTTP pool, all taken at once.
async fn pooled_commit_settings(api: &TestApi, app: &TestApp) -> Vec<String> {
    let mut held = Vec::new();
    let mut settings = Vec::new();
    for _ in 0..HTTP_CONNECTIONS {
        let mut tx = api.db.http.begin(app.id).await.expect("begin");
        let setting: String = sqlx::query_scalar("SHOW synchronous_commit")
            .fetch_one(&mut *tx)
            .await
            .expect("setting");
        settings.push(setting);
        held.push(tx);
    }
    settings
}

/// How much later than the first block the newer block of a test is: one Base block, 2 seconds.
const BLOCK_INTERVAL_SECONDS: u64 = 2;

/// Another request stores the same request id while this one signs. Between the two requests'
/// reads the app's payout wallet changes, a newer block is stored, and `NEXT_CONTRACT` replaces the
/// checkout contract in use, so the other request, served by an engine with a signer for
/// `NEXT_CONTRACT`, signs a receiver, a deadline, and a contract that each differ from what this
/// request read. With another body, this request is refused; with the same body, it gets the
/// other request's order byte for byte, every field the stored row's under the stored signature.
/// One order is stored either way, and it is the other request's.
#[tokio::test]
async fn a_request_id_stored_by_another_request_while_this_one_signs_gives_that_order_or_a_refusal()
{
    let next_deployment = CheckoutDeployment {
        contract: NEXT_CONTRACT,
        ..DEPLOYMENT
    };
    for same_body in [false, true] {
        let key = ControlledKey::new();
        let api = TestApi::with_key(key.clone()).await;
        let newer_time = api.first_block_time + BLOCK_INTERVAL_SECONDS;
        let newer_deadline = newer_time + ORDER_LIFETIME_SECONDS;
        let next_engine = api.another_engine(SIGNER_KEY, next_deployment).await;
        let app = api.create_app().await;
        let new_wallet = unique_address();
        let held_body = api.purchase(USER, ONE_USDC);
        let other_body = if same_body {
            held_body.clone()
        } else {
            api.purchase(USER, "2000000")
        };

        key.hold_next(1);
        let (held, (other, next)) =
            tokio::join!(api.post_order(&app.key, Some("raced"), &held_body), async {
                key.wait_held(1).await;
                api.set_payout(app.id, new_wallet).await;
                api.add_block(CHAIN, newer_time).await;
                set_contract_time(&api.db, api.contract_id, "retired_at").await;
                let next = insert_contract(&api.db, CHAIN, NEXT_CONTRACT, SIGNER).await;
                set_contract_time(&api.db, next, "verified_at").await;
                let other = next_engine
                    .post_order(&app.key, Some("raced"), &other_body)
                    .await;
                key.release(1);
                (other, next)
            });
        let other_order = other.order();
        assert_eq!(address_of(&other_order["receiver"]), new_wallet);
        assert_eq!(other_order["deadline"], newer_deadline);
        assert_eq!(
            address_of(&other_order["checkout_contract"]["address"]),
            NEXT_CONTRACT
        );
        let digest = verified_digest(&other_order);
        if same_body {
            assert_eq!(held, other);
            assert_eq!(verified_digest(&held.order()), digest);
        } else {
            assert_eq!(held.code(422), "request_id_reused");
        }
        assert_eq!(api.order_count().await, 1);
        let stored = api.stored(other_order["id"].as_str().unwrap()).await;
        assert_eq!(stored.terms_digest, digest);
        assert_eq!(
            hex::encode_prefixed(&stored.signature),
            other_order["signature"]
        );
        assert_eq!(stored.receiver, new_wallet);
        assert_eq!(stored.deadline, Deadline::from_unix_seconds(newer_deadline));
        assert_eq!(stored.contract_id, next);
    }
}

/// A checkout contract retired while the order is signed: the insert is refused as no contract in
/// use, with no signature and no row.
#[tokio::test]
async fn a_contract_retired_while_the_order_is_signed_is_refused_as_no_contract_in_use() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    let body = api.purchase(USER, ONE_USDC);
    key.hold_next(1);
    let (refused, ()) = tokio::join!(api.post_order(&app.key, Some("retired"), &body), async {
        key.wait_held(1).await;
        set_contract_time(&api.db, api.contract_id, "retired_at").await;
        key.release(1);
    });
    assert_eq!(refused.code(503), "no_checkout_contract");
    assert_eq!(api.order_count().await, 0);
}

/// Requests that wait for the signer, as many as the pool has connections, hold no database
/// connection and no transaction: while every one of them waits, another app's request is
/// answered. Each then gets its order.
#[tokio::test]
async fn requests_waiting_for_the_signer_hold_no_database_connection() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    let other_app = api.create_app().await;
    let body = api.purchase(USER, ONE_USDC);
    let ids: Vec<String> = (0..HTTP_CONNECTIONS).map(|n| format!("held-{n}")).collect();

    key.hold_next(HTTP_CONNECTIONS as usize);
    let orders = join_all(
        ids.iter()
            .map(|id| api.post_order(&app.key, Some(id), &body)),
    );
    let served_meanwhile = async {
        key.wait_held(HTTP_CONNECTIONS).await;
        assert_eq!(
            api.http_backends_in_a_transaction().await,
            0,
            "requests that wait for the signer hold transactions open"
        );
        let lookup = api
            .get(&other_app.key, &format!("/v1/orders/{}", Uuid::now_v7()))
            .await;
        assert_eq!(lookup.code(404), "order_not_found");
        key.release(HTTP_CONNECTIONS as usize);
    };
    let (replies, ()) = tokio::join!(orders, served_meanwhile);
    for reply in replies {
        verified_digest(&reply.order());
    }
    assert_eq!(api.order_count().await, i64::from(HTTP_CONNECTIONS));
}

/// Requests whose bodies are held back, as many as the pool has connections, each past its key
/// check, hold no database connection and no transaction: another request is served meanwhile,
/// and each held request creates its order once its body arrives.
#[tokio::test]
async fn requests_whose_bodies_are_held_back_hold_no_database_connection() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let body = serde_json::to_vec(&api.purchase(USER, ONE_USDC)).unwrap();
    let mut held = Vec::new();
    for n in 0..HTTP_CONNECTIONS {
        let head = TestApi::purchase_head(&app.key, &format!("held-{n}"), body.len());
        let mut request = api.send_head(&head).await;
        request.wait_continue().await;
        held.push(request);
    }
    assert_eq!(api.http_backends_in_a_transaction().await, 0);
    let served = api
        .post_order(&app.key, Some("served"), &api.purchase(USER, ONE_USDC))
        .await;
    verified_digest(&served.order());

    for mut request in held {
        request.send(&body).await;
        verified_digest(&request.reply().await.order());
    }
    assert_eq!(api.order_count().await, i64::from(HTTP_CONNECTIONS) + 1);
}

/// A user id of the longest length the API takes is an order like any other: signed and stored
/// with the app's payout wallet as receiver. Its last byte counts in the request hash: the request
/// id sent again with a user id that differs only there is refused, and the stored order stays as
/// it was.
#[tokio::test]
async fn an_order_for_the_longest_user_id_pays_the_payout_wallet_and_its_last_byte_counts() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let user = "u".repeat(LONGEST_ID);
    let first = api
        .post_order(&app.key, Some("long"), &api.purchase(&user, ONE_USDC))
        .await;
    let order = first.order();
    assert_eq!(order["user_id"], user.as_str());
    assert_eq!(address_of(&order["receiver"]), app.payout);
    verified_digest(&order);
    let stored = api.stored(order["id"].as_str().unwrap()).await;
    assert_eq!(stored.receiver, app.payout);
    assert_eq!(stored.user_id, user);

    let last_byte_changed = format!("{}v", &user[..LONGEST_ID - 1]);
    let reused = api
        .post_order(
            &app.key,
            Some("long"),
            &api.purchase(&last_byte_changed, ONE_USDC),
        )
        .await;
    assert_eq!(reused.code(422), "request_id_reused");
    assert_eq!(api.stored(order["id"].as_str().unwrap()).await, stored);
    assert_eq!(
        api.post_order(&app.key, Some("long"), &api.purchase(&user, ONE_USDC))
            .await,
        first
    );
    assert_eq!(api.order_count().await, 1);
}
