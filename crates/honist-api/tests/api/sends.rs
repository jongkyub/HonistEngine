//! Sends through `POST /v1/orders`: user A pays user B's linked wallet through the checkout
//! contract in use. The engine reads the link before the signer signs, with no transaction open
//! while it signs, and the database checks the link again when the order is inserted: a relink
//! committed in between refuses the send, and the same request again pays the new wallet.

use alloy_primitives::Address;
use alloy_signer_local::PrivateKeySigner;
use futures_util::future::join_all;
use honist_db::Db;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::chain::sign;
use crate::link_pages::{
    Page, link, link_with, message, open, open_reply, proof, wait_until, wallet_link,
};
use crate::support::{
    CHAIN, ControlledKey, HTTP_CONNECTIONS, LONGEST_ID, ONE_USDC, Reply, TestApi, TestApp,
    address_of, insert_token, set_contract_time, unique_address, verified_digest,
};

const PAYER: &str = "alice";
const RECEIVER: &str = "bob";
/// Sends that wait at the signer together while their receiving user relinks.
const OVERLAPPING_SENDS: usize = 3;
/// Races of a send and a relink of its receiving user, run with each of the two sent first.
const RACES: usize = 50;

/// A send of one USDC from `user` to `receiving`.
pub fn send_body(api: &TestApi, user: &str, receiving: &str) -> Value {
    let mut body = api.purchase(user, ONE_USDC);
    body["kind"] = json!("send");
    body["receiving_user_id"] = json!(receiving);
    body
}

async fn send(api: &TestApi, app: &TestApp, request_id: &str, body: &Value) -> Reply {
    api.post_order(&app.key, Some(request_id), body).await
}

/// An order's stored kind and receiving user, as the superuser reads them.
async fn stored_kind(api: &TestApi, order: &Value) -> (String, Option<String>) {
    let id = Uuid::parse_str(order["id"].as_str().expect("id")).expect("id");
    sqlx::query_as("SELECT kind::text, receiving_user_id FROM orders WHERE id = $1")
        .bind(id)
        .fetch_one(&api.db.superuser)
        .await
        .expect("order")
}

/// How many orders of `app` hold `request_id`, as the superuser reads them.
async fn orders_with_request_id(api: &TestApi, app: &TestApp, request_id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM orders WHERE app_id = $1 AND request_id = $2")
        .bind(Db(app.id))
        .bind(request_id)
        .fetch_one(&api.db.superuser)
        .await
        .expect("count")
}

/// `key` links itself on `page`, and no `honist_http` backend waits for a lock before the proof's
/// reply comes back: a relink that waits for a send fails here, naming that wait.
async fn relink_waiting_for_no_send(api: &TestApi, page: &Page, key: &PrivateKeySigner) -> Reply {
    let relinking = link_with(api, page, key);
    tokio::pin!(relinking);
    let waits = wait_until("a honist_http backend waiting for a lock", || async {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND usename = $1 AND wait_event_type = 'Lock'",
        )
        .bind(honist_db::HTTP_ROLE)
        .fetch_one(&api.db.superuser)
        .await
        .expect("pg_stat_activity");
        waiting > 0
    });
    tokio::select! {
        relinked = &mut relinking => relinked,
        () = waits => panic!("the relink waited for a lock while sends waited for the signer"),
    }
}

/// From here on, each send's transaction records, as it commits, the receiving user's wallet link
/// as the database holds it then: a deferred trigger reads the link at the commit, while the
/// order's own check holds the link row locked until the commit ends.
async fn record_links_at_commit(api: &TestApi) {
    sqlx::raw_sql(
        "CREATE TABLE test_links_at_commit (order_id uuid PRIMARY KEY, link bytea NOT NULL); \
         CREATE FUNCTION test_record_link_at_commit() RETURNS trigger \
             LANGUAGE plpgsql SECURITY DEFINER AS $$ \
         BEGIN \
             INSERT INTO test_links_at_commit \
                 SELECT NEW.id, address FROM wallet_links \
                 WHERE app_id = NEW.app_id AND user_id = NEW.receiving_user_id; \
             RETURN NULL; \
         END $$; \
         CREATE CONSTRAINT TRIGGER test_record_link_at_commit AFTER INSERT ON orders \
             DEFERRABLE INITIALLY DEFERRED \
             FOR EACH ROW WHEN (NEW.kind = 'send') \
             EXECUTE FUNCTION test_record_link_at_commit();",
    )
    .execute(&mut api.db.owner().await)
    .await
    .expect("recording trigger");
}

/// The stored receiver of the send `request_id` names, and the link its transaction recorded as it
/// committed, or `None` when no order holds that request id.
async fn receiver_and_link_at_commit(
    api: &TestApi,
    app: &TestApp,
    request_id: &str,
) -> Option<(Address, Option<Address>)> {
    sqlx::query_as::<_, (Db<Address>, Option<Db<Address>>)>(
        "SELECT o.receiver, c.link FROM orders o \
         LEFT JOIN test_links_at_commit c ON c.order_id = o.id \
         WHERE o.app_id = $1 AND o.request_id = $2",
    )
    .bind(Db(app.id))
    .bind(request_id)
    .fetch_optional(&api.db.superuser)
    .await
    .expect("order and link")
    .map(|(receiver, link)| (receiver.0, link.map(|link| link.0)))
}

/// A send is signed for the receiving user's linked wallet: not the paying user's linked wallet,
/// and not the app's payout wallet. Its reply, its lookup, and the paying user's list name the
/// receiving user; a purchase's reply has no such field.
#[tokio::test]
async fn a_send_pays_the_receiving_users_linked_wallet() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let payer_wallet = link(&api, &app, PAYER).await;
    let receiver_wallet = link(&api, &app, RECEIVER).await;
    assert_ne!(payer_wallet, receiver_wallet);

    let order = send(&api, &app, "send-1", &send_body(&api, PAYER, RECEIVER))
        .await
        .order();
    assert_eq!(order["kind"], "send");
    assert_eq!(order["user_id"], PAYER);
    assert_eq!(order["receiving_user_id"], RECEIVER);
    assert_eq!(address_of(&order["receiver"]), receiver_wallet);
    verified_digest(&order);
    let id = order["id"].as_str().expect("id");
    assert_eq!(api.stored(id).await.receiver, receiver_wallet);
    assert_eq!(
        stored_kind(&api, &order).await,
        ("send".to_owned(), Some(RECEIVER.to_owned()))
    );

    let looked_up = api.get(&app.key, &format!("/v1/orders/{id}")).await;
    assert_eq!(looked_up.json(), order);
    let listed = api
        .get(&app.key, &format!("/v1/users/{PAYER}/orders"))
        .await
        .json();
    assert_eq!(listed["orders"], json!([order]));

    let purchase = send(&api, &app, "purchase-1", &api.purchase(PAYER, ONE_USDC))
        .await
        .order();
    assert_eq!(address_of(&purchase["receiver"]), app.payout);
    assert!(purchase.get("receiving_user_id").is_none(), "{purchase}");
    assert_eq!(
        stored_kind(&api, &purchase).await,
        ("purchase".to_owned(), None)
    );
}

/// A send to a user with no link in this app is refused with its own code and stores nothing,
/// also when that user id has a link in another app.
#[tokio::test]
async fn a_send_to_a_user_without_a_link_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let other_app = api.create_app().await;
    link(&api, &other_app, RECEIVER).await;
    let reply = send(&api, &app, "send-1", &send_body(&api, PAYER, RECEIVER)).await;
    assert_eq!(reply.code(422), "no_wallet_link");
    assert_eq!(api.order_count().await, 0);
}

/// A user cannot send to themselves, even with a linked wallet.
#[tokio::test]
async fn a_send_to_oneself_is_refused() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    link(&api, &app, PAYER).await;
    let reply = send(&api, &app, "send-1", &send_body(&api, PAYER, PAYER)).await;
    assert_eq!(reply.code(422), "send_to_self");
    assert_eq!(api.order_count().await, 0);
}

/// A send to oneself is a send to the same user id byte for byte: `alice` pays `alice ` and
/// ` alice`, which are other users with wallets of their own, and `alice ` cannot pay `alice `.
#[tokio::test]
async fn a_send_between_user_ids_that_differ_by_a_space_is_not_a_send_to_oneself() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let trailing = link(&api, &app, "alice%20").await;
    let leading = link(&api, &app, "%20alice").await;
    link(&api, &app, "alice").await;
    let one = send(&api, &app, "s1", &send_body(&api, "alice", "alice ")).await;
    assert_eq!(address_of(&one.order()["receiver"]), trailing);
    let two = send(&api, &app, "s2", &send_body(&api, "alice ", " alice")).await;
    assert_eq!(address_of(&two.order()["receiver"]), leading);
    let own = send(&api, &app, "s3", &send_body(&api, "alice ", "alice ")).await;
    assert_eq!(own.code(422), "send_to_self");
}

/// A send to oneself is a send to the same user id, byte for byte: `Alice` may pay `alice`, and
/// `alex` may pay `alice`.
#[tokio::test]
async fn a_send_between_user_ids_that_look_alike_is_not_a_send_to_oneself() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let wallet = link(&api, &app, "alice").await;
    for (request_id, payer) in [("send-1", "Alice"), ("send-2", "alex")] {
        let order = send(&api, &app, request_id, &send_body(&api, payer, "alice"))
            .await
            .order();
        assert_eq!(address_of(&order["receiver"]), wallet, "{payer}");
    }
    let reply = send(&api, &app, "send-3", &send_body(&api, "alice", "alice")).await;
    assert_eq!(reply.code(422), "send_to_self");
}

/// A receiving user id is matched and kept exactly as sent: the link of `Bob` is not the link of
/// `bob`, a send to `BOB` finds no link, and the stored order and its reply carry `Bob`.
#[tokio::test]
async fn a_receiving_user_id_is_matched_and_kept_exactly_as_sent() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let lower = link(&api, &app, "bob").await;
    let mixed = link(&api, &app, "Bob").await;
    assert_ne!(lower, mixed);

    let to_mixed = send(&api, &app, "send-1", &send_body(&api, PAYER, "Bob"))
        .await
        .order();
    assert_eq!(address_of(&to_mixed["receiver"]), mixed);
    assert_eq!(to_mixed["receiving_user_id"], "Bob");
    assert_eq!(
        stored_kind(&api, &to_mixed).await,
        ("send".to_owned(), Some("Bob".to_owned()))
    );
    let to_lower = send(&api, &app, "send-2", &send_body(&api, PAYER, "bob"))
        .await
        .order();
    assert_eq!(address_of(&to_lower["receiver"]), lower);

    let reply = send(&api, &app, "send-3", &send_body(&api, PAYER, "BOB")).await;
    assert_eq!(reply.code(422), "no_wallet_link");
    assert_eq!(api.order_count().await, 2);
}

/// A purchase names no receiving user, a send names one, a kind is `purchase` or `send`, and a
/// receiving user id follows the user id rule. A purchase that writes its kind out is the
/// purchase that leaves it out.
#[tokio::test]
async fn an_order_body_names_its_kind_and_receiving_user() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    link(&api, &app, RECEIVER).await;
    let mut purchase_with_receiver = api.purchase(PAYER, ONE_USDC);
    purchase_with_receiver["receiving_user_id"] = json!(RECEIVER);
    let mut send_without_receiver = api.purchase(PAYER, ONE_USDC);
    send_without_receiver["kind"] = json!("send");
    let mut unknown_kind = send_body(&api, PAYER, RECEIVER);
    unknown_kind["kind"] = json!("gift");
    for (case, body) in [
        ("purchase with a receiver", &purchase_with_receiver),
        ("send without a receiver", &send_without_receiver),
        ("unknown kind", &unknown_kind),
    ] {
        let reply = send(&api, &app, case, body).await;
        assert_eq!(reply.code(400), "invalid_body", "{case}");
    }
    for receiving in [String::new(), "b".repeat(256), "bo\nb".to_owned()] {
        let reply = send(&api, &app, "bad", &send_body(&api, PAYER, &receiving)).await;
        assert_eq!(reply.code(400), "invalid_user_id", "{receiving:?}");
    }
    assert_eq!(api.order_count().await, 0);

    let left_out = send(&api, &app, "p", &api.purchase(PAYER, ONE_USDC)).await;
    let mut written = api.purchase(PAYER, ONE_USDC);
    written["kind"] = json!("purchase");
    assert_eq!(send(&api, &app, "p", &written).await, left_out);
    assert_eq!(api.order_count().await, 1);
}

/// One request id gives one order: the same send again gives that order, and a request id reused
/// for another receiving user, another paying user, or a purchase is refused. A request id first
/// used by a purchase is refused for a send.
#[tokio::test]
async fn the_request_id_rule_holds_for_sends() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    link(&api, &app, RECEIVER).await;
    link(&api, &app, "carol").await;
    let body = send_body(&api, PAYER, RECEIVER);
    let first = send(&api, &app, "send-1", &body).await;
    verified_digest(&first.order());
    assert_eq!(send(&api, &app, "send-1", &body).await, first);
    for (case, other) in [
        ("another receiving user", send_body(&api, PAYER, "carol")),
        ("another paying user", send_body(&api, "dave", RECEIVER)),
        ("a purchase", api.purchase(PAYER, ONE_USDC)),
    ] {
        let reply = send(&api, &app, "send-1", &other).await;
        assert_eq!(reply.code(422), "request_id_reused", "{case}");
    }
    let purchase = send(&api, &app, "purchase-1", &api.purchase(PAYER, ONE_USDC)).await;
    verified_digest(&purchase.order());
    let reply = send(&api, &app, "purchase-1", &body).await;
    assert_eq!(reply.code(422), "request_id_reused");
    assert_eq!(api.order_count().await, 2);
}

/// A relink that commits before the send reads the link is the wallet the send pays.
#[tokio::test]
async fn a_relink_before_the_send_is_the_wallet_it_pays() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let first = link(&api, &app, RECEIVER).await;
    let second = link(&api, &app, RECEIVER).await;
    assert_ne!(first, second);
    let order = send(&api, &app, "send-1", &send_body(&api, PAYER, RECEIVER))
        .await
        .order();
    assert_eq!(address_of(&order["receiver"]), second);
    verified_digest(&order);
}

/// An app may use wallet addresses as its user ids. A send to such a user pays the wallet that
/// user linked, never the address the user id spells.
#[tokio::test]
async fn a_send_to_a_user_whose_id_is_an_address_pays_that_users_link() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let user = unique_address().to_checksum(None);
    let linked = link(&api, &app, &user).await;
    let order = send(&api, &app, "send-1", &send_body(&api, PAYER, &user))
        .await
        .order();
    assert_eq!(address_of(&order["receiver"]), linked);
    verified_digest(&order);
    assert_eq!(
        api.stored(order["id"].as_str().expect("id")).await.receiver,
        linked
    );
}

/// Sends that wait for the signer, as many as the HTTP pool has connections, hold no database
/// connection and no transaction: while every one of them waits, another app's request is
/// answered, and so are a link page's message route and proof route. Each send then gets its
/// order.
#[tokio::test]
async fn sends_waiting_for_the_signer_hold_no_database_connection() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    let other_app = api.create_app().await;
    let receiver_wallet = link(&api, &app, RECEIVER).await;
    let page = open(&api, &other_app, RECEIVER).await;
    let page_key = PrivateKeySigner::random();
    let body = send_body(&api, PAYER, RECEIVER);
    let ids: Vec<String> = (0..HTTP_CONNECTIONS).map(|n| format!("held-{n}")).collect();

    key.hold_next(HTTP_CONNECTIONS as usize);
    let sends = join_all(ids.iter().map(|id| send(&api, &app, id, &body)));
    let served_meanwhile = async {
        key.wait_held(HTTP_CONNECTIONS).await;
        assert_eq!(
            api.http_backends_in_a_transaction().await,
            0,
            "sends that wait for the signer hold transactions open"
        );
        let lookup = api
            .get(&other_app.key, &format!("/v1/orders/{}", Uuid::now_v7()))
            .await;
        assert_eq!(lookup.code(404), "order_not_found");
        let linked = link_with(&api, &page, &page_key).await;
        assert_eq!(linked.status, 200, "{}", linked.text());
        key.release(HTTP_CONNECTIONS as usize);
    };
    let (replies, ()) = tokio::join!(sends, served_meanwhile);
    for reply in replies {
        let order = reply.order();
        assert_eq!(address_of(&order["receiver"]), receiver_wallet);
        verified_digest(&order);
    }
    assert_eq!(
        wallet_link(&api, other_app.id, RECEIVER)
            .await
            .map(|(a, _)| a),
        Some(page_key.address())
    );
}

/// A relink that commits while a send waits for its signature makes the database refuse the
/// send's terms, which pay the old wallet: the reply is a 503 `wallet_link_changed` with no
/// signature, no order holds the request id, and the same request sent again gets an order
/// signed for the new wallet.
#[tokio::test]
async fn a_relink_while_a_send_is_signed_asks_for_the_same_request_again() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    let first = link(&api, &app, RECEIVER).await;
    let page = open(&api, &app, RECEIVER).await;
    let relink_key = PrivateKeySigner::random();
    let body = send_body(&api, PAYER, RECEIVER);

    key.hold_next(1);
    let (refused, relinked) = tokio::join!(send(&api, &app, "send-1", &body), async {
        key.wait_held(1).await;
        let relinked = relink_waiting_for_no_send(&api, &page, &relink_key).await;
        key.release(1);
        relinked
    });
    assert_eq!(relinked.status, 200, "{}", relinked.text());
    assert_eq!(refused.code(503), "wallet_link_changed");
    assert_eq!(orders_with_request_id(&api, &app, "send-1").await, 0);

    let order = send(&api, &app, "send-1", &body).await.order();
    assert_eq!(address_of(&order["receiver"]), relink_key.address());
    assert_ne!(relink_key.address(), first);
    verified_digest(&order);
    assert_eq!(api.order_count().await, 1);
}

/// A send refused with `wallet_link_changed` leaves its request id free: no order holds it, so a
/// send to another receiving user under that id gets an order of its own.
#[tokio::test]
async fn a_send_refused_for_a_relink_leaves_its_request_id_free() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    link(&api, &app, RECEIVER).await;
    let carol_wallet = link(&api, &app, "carol").await;
    let page = open(&api, &app, RECEIVER).await;
    let relink_key = PrivateKeySigner::random();
    let body = send_body(&api, PAYER, RECEIVER);

    key.hold_next(1);
    let (refused, relinked) = tokio::join!(send(&api, &app, "send-1", &body), async {
        key.wait_held(1).await;
        let relinked = relink_waiting_for_no_send(&api, &page, &relink_key).await;
        key.release(1);
        relinked
    });
    assert_eq!(relinked.status, 200, "{}", relinked.text());
    assert_eq!(refused.code(503), "wallet_link_changed");

    let other = send(&api, &app, "send-1", &send_body(&api, PAYER, "carol"))
        .await
        .order();
    assert_eq!(other["receiving_user_id"], "carol");
    assert_eq!(address_of(&other["receiver"]), carol_wallet);
    verified_digest(&other);
    assert_eq!(api.order_count().await, 1);
}

/// A relink that starts while three sends to the same user wait for the signer together commits
/// without waiting for any of them. Each of the three was signed for the old wallet, so the
/// database then refuses each, and none is stored.
#[tokio::test]
async fn a_relink_during_overlapping_sends_waits_for_none_of_them() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    link(&api, &app, RECEIVER).await;
    let page = open(&api, &app, RECEIVER).await;
    let relink_key = PrivateKeySigner::random();
    let body = send_body(&api, PAYER, RECEIVER);
    let ids: Vec<String> = (0..OVERLAPPING_SENDS)
        .map(|n| format!("send-{n}"))
        .collect();

    key.hold_next(OVERLAPPING_SENDS);
    let sends = join_all(ids.iter().map(|id| send(&api, &app, id, &body)));
    let relink_meanwhile = async {
        key.wait_held(OVERLAPPING_SENDS as u32).await;
        let relinked = relink_waiting_for_no_send(&api, &page, &relink_key).await;
        assert_eq!(relinked.status, 200, "{}", relinked.text());
        assert_eq!(
            wallet_link(&api, app.id, RECEIVER).await.map(|(a, _)| a),
            Some(relink_key.address())
        );
        key.release(OVERLAPPING_SENDS);
    };
    let (replies, ()) = tokio::join!(sends, relink_meanwhile);
    for reply in replies {
        assert_eq!(reply.code(503), "wallet_link_changed");
    }
    assert_eq!(api.order_count().await, 0);
}

/// A send and a relink of its receiving user race, `RACES` times with the send sent first and
/// `RACES` times with the relink's proof sent first. After each race, the rows show that a stored
/// send pays the link as the database held it when the send's transaction committed. A send the
/// database refused stores nothing, and the same request again pays the new link.
#[tokio::test]
async fn a_send_racing_a_relink_pays_the_link_its_transaction_committed_with() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    link(&api, &app, RECEIVER).await;
    record_links_at_commit(&api).await;
    let body = send_body(&api, PAYER, RECEIVER);
    for send_first in [true, false] {
        let (mut old, mut new, mut refused) = (0, 0, 0);
        for race in 0..RACES {
            let old_link = wallet_link(&api, app.id, RECEIVER).await.map(|(a, _)| a);
            let page = open(&api, &app, RECEIVER).await;
            let relink_key = PrivateKeySigner::random();
            let signature = sign(
                &relink_key,
                &message(&api, &page, relink_key.address()).await,
            );
            let request_id = format!("race-{send_first}-{race}");
            let sending = send(&api, &app, &request_id, &body);
            let relinking = proof(
                &api,
                &page.app_id,
                &page.token,
                relink_key.address(),
                &signature,
            );
            let (sent, relinked) = if send_first {
                tokio::join!(biased; sending, relinking)
            } else {
                let (relinked, sent) = tokio::join!(biased; relinking, sending);
                (sent, relinked)
            };
            assert_eq!(relinked.status, 200, "{}", relinked.text());

            if sent.status == 201 {
                if Some(address_of(&sent.json()["receiver"])) == old_link {
                    old += 1;
                } else {
                    new += 1;
                }
            } else {
                assert_eq!(sent.code(503), "wallet_link_changed", "{request_id}");
                assert_eq!(
                    receiver_and_link_at_commit(&api, &app, &request_id).await,
                    None,
                    "{request_id}"
                );
                refused += 1;
                let again = send(&api, &app, &request_id, &body).await.order();
                assert_eq!(address_of(&again["receiver"]), relink_key.address());
            }
            let (receiver, link_at_commit) = receiver_and_link_at_commit(&api, &app, &request_id)
                .await
                .expect("a stored send");
            assert_eq!(Some(receiver), link_at_commit, "{request_id}");
        }
        println!(
            "send sent first: {send_first}; {old} paid the old link, {new} the new link, \
             {refused} refused and sent again"
        );
    }
}

/// A send whose receiving user's linked wallet has since become a token is refused as
/// `receiver_refused`, the purchase's code for a receiver that is no wallet, and stores nothing.
#[tokio::test]
async fn a_send_to_a_link_that_became_a_token_is_refused_as_no_wallet() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let wallet = link(&api, &app, RECEIVER).await;
    insert_token(&api.db, CHAIN, wallet).await;
    let reply = send(&api, &app, "token", &send_body(&api, PAYER, RECEIVER)).await;
    assert_eq!(reply.code(422), "receiver_refused");
    assert_eq!(api.order_count().await, 0);
}

/// The request hash of a send covers the receiving user id whole, in its own case and to its last
/// byte: under the request id of a send to `bob`, a send to an id that differs only in case, in a
/// space, or in one byte is another request, and so is a send to an id that agrees with a stored
/// one in its first 103 bytes and differs in its 104th.
#[tokio::test]
async fn a_sends_request_hash_covers_the_receiving_user_id_whole() {
    let api = TestApi::new().await;
    let app = api.create_app().await;
    link(&api, &app, "bob").await;
    send(&api, &app, "r", &send_body(&api, PAYER, "bob"))
        .await
        .order();
    for other in ["Bob", " bob", "bob ", "bobx", "bo"] {
        let reply = send(&api, &app, "r", &send_body(&api, PAYER, other)).await;
        assert_eq!(reply.code(422), "request_id_reused", "{other:?}");
    }
    let common = format!("bob{}", "x".repeat(100));
    let (one, two) = (format!("{common}1"), format!("{common}2"));
    link(&api, &app, &one).await;
    send(&api, &app, "long", &send_body(&api, PAYER, &one))
        .await
        .order();
    let reply = send(&api, &app, "long", &send_body(&api, PAYER, &two)).await;
    assert_eq!(reply.code(422), "request_id_reused");
    assert_eq!(api.order_count().await, 2);
}

/// A send sent again under its request id gets its stored order with nothing read or signed
/// again: it still comes back once the checkout contract is retired and the signer fails.
#[tokio::test]
async fn a_stored_send_comes_back_with_nothing_read_or_signed_again() {
    let key = ControlledKey::new();
    let api = TestApi::with_key(key.clone()).await;
    let app = api.create_app().await;
    link(&api, &app, RECEIVER).await;
    let body = send_body(&api, PAYER, RECEIVER);
    let first = send(&api, &app, "again", &body).await;
    first.order();
    set_contract_time(&api.db, api.contract_id, "retired_at").await;
    key.set_failing(true);
    assert_eq!(send(&api, &app, "again", &body).await, first);
}

/// The longest receiving user id is 255 bytes, counted in bytes: 85 three-byte characters are a
/// user with a link to pay, and one more byte is refused, as a send's receiving user and as the
/// user of a link page.
#[tokio::test]
async fn a_receiving_user_id_is_at_most_255_bytes() {
    const THREE_BYTE_CHARACTERS: usize = 85;
    let api = TestApi::new().await;
    let app = api.create_app().await;
    let longest = "한".repeat(THREE_BYTE_CHARACTERS);
    assert_eq!(longest.len(), LONGEST_ID);
    let too_long = format!("{longest}a");
    link(&api, &app, &longest).await;
    send(&api, &app, "a", &send_body(&api, PAYER, &longest))
        .await
        .order();
    let reply = send(&api, &app, "b", &send_body(&api, PAYER, &too_long)).await;
    assert_eq!(reply.code(400), "invalid_user_id");
    let page = open_reply(&api, &app.key, &too_long).await;
    assert_eq!(page.code(400), "invalid_user_id");
}
