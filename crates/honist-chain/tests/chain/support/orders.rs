//! Apps and orders as the engine creates them, and what the reader wrote for them: payment
//! records, order history rows, and messages, read back as the superuser.

use alloy_primitives::{Address, B256};
use honist_checkout::{ChainId, CheckoutDeployment, OrderId, OrderTerms};
use honist_db::{AppId, Db};
use serde_json::{Value, json};
use uuid::Uuid;

use super::TestDb;

/// The user every test order belongs to.
pub const USER: &str = "user-1";
/// The receiving user of a send.
pub const RECEIVING_USER: &str = "user-2";
/// A signature's length. The database stores it and checks nothing in it.
const SIGNATURE_LEN: usize = 65;
/// The block number a history row that [`TestDb::status_change`] writes names.
const SEEDED_BLOCK: i64 = 0;

/// An order as the reader leaves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderState {
    pub status: String,
    pub sequence: i64,
    pub payment_record_id: Option<i64>,
    pub payer: Option<Address>,
}

/// One `order_history` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct History {
    pub sequence: i64,
    pub event: String,
    pub old_status: String,
    pub new_status: String,
    pub payment_record_id: Option<i64>,
    /// The block a row not caused by a payment record names: the usable safe block of an expiry.
    pub block_number: Option<i64>,
}

/// One message of an order.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub sequence: i64,
    pub kind: String,
    pub body: Value,
}

/// One `payment_records` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub id: i64,
    pub contract_id: i64,
    pub block_number: u64,
    pub block_hash: B256,
    pub transaction: B256,
    pub log_index: u64,
    pub order_id: OrderId,
    pub payer: Address,
    pub transfer: Option<u64>,
    pub dropped: bool,
    pub applied: bool,
}

type RecordRow = (
    i64,
    i64,
    i64,
    Db<B256>,
    Db<B256>,
    i64,
    Db<OrderId>,
    Db<Address>,
    Option<i64>,
    bool,
    bool,
);

/// An `order_history` row: sequence, event, old and new status, payment record, block.
type HistoryRow = (i64, String, String, String, Option<i64>, Option<i64>);

/// One order the HTTP path created.
#[derive(Clone, Copy, Debug)]
pub struct Order {
    pub id: OrderId,
    pub chain: ChainId,
    pub terms: OrderTerms,
    pub request_id: Uuid,
}

impl Order {
    /// The order snapshot a message body carries after the change to `status` and `sequence`.
    pub fn snapshot(&self, status: &str, sequence: i64) -> Value {
        json!({
            "id": self.id.as_uuid().to_string(),
            "kind": "purchase",
            "user_id": USER,
            "token": {
                "chain_id": self.chain.get(),
                "address": self.terms.token.get().to_checksum(None),
            },
            "amount": self.terms.amount.get().to_string(),
            "receiver": self.terms.receiver.get().to_checksum(None),
            "deadline": self.terms.deadline.unix_seconds(),
            "status": status,
            "request_id": self.request_id.to_string(),
            "sequence": sequence,
        })
    }
}

/// A payment record as a message body names it.
pub fn payment_json(transaction: B256, payer: Address) -> Value {
    json!({"transaction_id": transaction.to_string(), "payer": payer.to_checksum(None)})
}

/// Checks that `message` reports history row `sequence` as a message of `kind` whose body holds
/// exactly `type`, an RFC 3339 `timestamp`, and `data`.
pub fn assert_message(message: &Message, sequence: i64, kind: &str, data: Value) {
    assert_eq!(
        (message.sequence, message.kind.as_str()),
        (sequence, kind),
        "{message:?}"
    );
    let body = message.body.as_object().expect("a JSON object");
    assert_eq!(
        body.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["data", "timestamp", "type"],
        "{message:?}"
    );
    assert_eq!(body["type"], json!(kind));
    body["timestamp"]
        .as_str()
        .expect("a timestamp string")
        .parse::<jiff::Timestamp>()
        .expect("an RFC 3339 timestamp");
    assert_eq!(body["data"], data, "{kind}");
}

impl History {
    pub fn new(
        sequence: i64,
        event: &str,
        old_status: &str,
        new_status: &str,
        payment_record_id: i64,
    ) -> Self {
        Self {
            sequence,
            event: event.to_owned(),
            old_status: old_status.to_owned(),
            new_status: new_status.to_owned(),
            payment_record_id: Some(payment_record_id),
            block_number: None,
        }
    }

    /// A row caused by block `block` rather than a payment record.
    pub fn at_block(
        sequence: i64,
        event: &str,
        old_status: &str,
        new_status: &str,
        block: u64,
    ) -> Self {
        Self {
            payment_record_id: None,
            block_number: Some(i64::try_from(block).expect("block")),
            ..Self::new(sequence, event, old_status, new_status, 0)
        }
    }
}

impl TestDb {
    /// Adds an app whose payout wallet is `payout`.
    pub async fn add_app(&self, payout: Address) -> AppId {
        let app = AppId::from_uuid(Uuid::now_v7());
        sqlx::query(
            "INSERT INTO apps (id, name, payout_wallet, payout_wallet_proven_at, webhook_url, \
                 api_key_hash, webhook_secret, webhook_secret_nonce) \
             VALUES ($1, 'app', $2, now(), 'https://app.example/hook', $3, '\\x00', '\\x00')",
        )
        .bind(Db(app))
        .bind(Db(payout))
        .bind(Db(B256::from(alloy_primitives::keccak256(
            app.as_uuid().as_bytes(),
        ))))
        .execute(&self.superuser)
        .await
        .expect("app");
        app
    }

    /// Marks checkout contract row `contract` verified, which puts it in use.
    pub async fn verify(&self, contract: i64) {
        sqlx::query("UPDATE checkout_contracts SET verified_at = now() WHERE id = $1")
            .bind(contract)
            .execute(&self.superuser)
            .await
            .expect("verify");
    }

    /// Creates a purchase of `terms` for `app`, signed for checkout contract row `contract`, which
    /// is `deployment`, as the HTTP path creates one.
    pub async fn create_order(
        &self,
        app: AppId,
        contract: i64,
        deployment: &CheckoutDeployment,
        terms: &OrderTerms,
    ) -> Order {
        self.insert_order(app, contract, deployment, terms, None)
            .await
    }

    /// Creates a send of `terms` from `USER` to `RECEIVING_USER`, whose wallet link holds the
    /// terms' receiver, as the HTTP path creates one.
    pub async fn create_send(
        &self,
        app: AppId,
        contract: i64,
        deployment: &CheckoutDeployment,
        terms: &OrderTerms,
    ) -> Order {
        let mut tx = self.http.begin(app).await.expect("begin");
        sqlx::query(
            "INSERT INTO wallet_links (app_id, user_id, address, proven_at) \
             VALUES ($1, $2, $3, now())",
        )
        .bind(Db(app))
        .bind(RECEIVING_USER)
        .bind(Db(terms.receiver.get()))
        .execute(&mut *tx)
        .await
        .expect("wallet link");
        tx.commit().await.expect("commit");
        self.insert_order(app, contract, deployment, terms, Some(RECEIVING_USER))
            .await
    }

    async fn insert_order(
        &self,
        app: AppId,
        contract: i64,
        deployment: &CheckoutDeployment,
        terms: &OrderTerms,
        receiving_user: Option<&str>,
    ) -> Order {
        let token: i64 =
            sqlx::query_scalar("SELECT id FROM tokens WHERE chain_id = $1 AND address = $2")
                .bind(Db(deployment.chain_id))
                .bind(Db(terms.token.get()))
                .fetch_one(&self.superuser)
                .await
                .expect("token row");
        // The HTTP path names the chain's highest stored block, where the second fetch starts.
        let created_block: i64 = sqlx::query_scalar(
            "SELECT coalesce(max(number), 0) FROM block_fingerprints WHERE chain_id = $1",
        )
        .bind(Db(deployment.chain_id))
        .fetch_one(&self.superuser)
        .await
        .expect("stored tip");
        let request_id = Uuid::now_v7();
        let terms_digest = deployment.terms_digest(terms);
        let mut tx = self.http.begin(app).await.expect("begin");
        sqlx::query(
            "INSERT INTO orders (id, app_id, kind, user_id, receiving_user_id, receiver, token_id, \
                 amount, deadline, checkout_contract_id, terms_digest, signature, request_id, \
                 request_hash, created_block) \
             VALUES ($1, $2, $3::order_kind, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
        )
        .bind(Db(terms.order_id))
        .bind(Db(app))
        .bind(if receiving_user.is_some() {
            "send"
        } else {
            "purchase"
        })
        .bind(USER)
        .bind(receiving_user)
        .bind(Db(terms.receiver.get()))
        .bind(token)
        .bind(Db(terms.amount))
        .bind(Db(terms.deadline))
        .bind(contract)
        .bind(Db(terms_digest))
        .bind(vec![0u8; SIGNATURE_LEN])
        .bind(request_id.to_string())
        .bind(Db(B256::from(alloy_primitives::keccak256(
            request_id.as_bytes(),
        ))))
        .bind(created_block)
        .execute(&mut *tx)
        .await
        .expect("order");
        tx.commit().await.expect("commit");
        Order {
            id: terms.order_id,
            chain: deployment.chain_id,
            terms: *terms,
            request_id,
        }
    }

    pub async fn order(&self, id: OrderId) -> OrderState {
        let (status, sequence, payment_record_id, payer): (
            String,
            i64,
            Option<i64>,
            Option<Db<Address>>,
        ) = sqlx::query_as(
            "SELECT status::text, sequence, payment_record_id, payer FROM orders WHERE id = $1",
        )
        .bind(Db(id))
        .fetch_one(&self.superuser)
        .await
        .expect("order");
        OrderState {
            status,
            sequence,
            payment_record_id,
            payer: payer.map(|payer| payer.0),
        }
    }

    /// The order's history rows, in sequence order.
    pub async fn history(&self, id: OrderId) -> Vec<History> {
        let rows: Vec<HistoryRow> = sqlx::query_as(
            "SELECT sequence, event::text, old_status::text, new_status::text, payment_record_id, \
                 block_number \
             FROM order_history WHERE order_id = $1 ORDER BY sequence",
        )
        .bind(Db(id))
        .fetch_all(&self.superuser)
        .await
        .expect("history");
        rows.into_iter()
            .map(
                |(sequence, event, old_status, new_status, payment_record_id, block_number)| {
                    History {
                        sequence,
                        event,
                        old_status,
                        new_status,
                        payment_record_id,
                        block_number,
                    }
                },
            )
            .collect()
    }

    /// The order's messages, in sequence order.
    pub async fn messages(&self, id: OrderId) -> Vec<Message> {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT sequence, kind::text, body FROM messages WHERE order_id = $1 ORDER BY sequence",
        )
        .bind(Db(id))
        .fetch_all(&self.superuser)
        .await
        .expect("messages");
        rows.into_iter()
            .map(|(sequence, kind, body)| Message {
                sequence,
                kind,
                body: serde_json::from_str(&body).expect("a JSON body"),
            })
            .collect()
    }

    /// Every message of every order, to check that a step wrote none.
    pub async fn message_count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM messages")
            .fetch_one(&self.superuser)
            .await
            .expect("messages")
    }

    /// Every payment record of `chain`, in block and log order.
    pub async fn records(&self, chain: ChainId) -> Vec<Record> {
        let rows: Vec<RecordRow> = sqlx::query_as(
            "SELECT id, checkout_contract_id, block_number, block_hash, tx_hash, log_index, \
                 order_id, payer, transfer_log_index, dropped_at IS NOT NULL, \
                 applied_at IS NOT NULL \
             FROM payment_records WHERE chain_id = $1 ORDER BY block_number, log_index, id",
        )
        .bind(Db(chain))
        .fetch_all(&self.superuser)
        .await
        .expect("payment records");
        rows.into_iter()
            .map(
                |(
                    id,
                    contract_id,
                    block_number,
                    block_hash,
                    transaction,
                    log_index,
                    order_id,
                    payer,
                    transfer,
                    dropped,
                    applied,
                )| Record {
                    id,
                    contract_id,
                    block_number: u64::try_from(block_number).expect("number"),
                    block_hash: block_hash.0,
                    transaction: transaction.0,
                    log_index: u64::try_from(log_index).expect("log index"),
                    order_id: order_id.0,
                    payer: payer.0,
                    transfer: transfer.map(|index| u64::try_from(index).expect("log index")),
                    dropped,
                    applied,
                },
            )
            .collect()
    }

    /// Moves `order` to `status` as the engine's one write path does, as the worker: the update,
    /// its history row, and the message the row calls for. Expires a waiting order or finalizes a
    /// `unsafe` one.
    pub async fn seed_status(&self, order: OrderId, status: &str) {
        self.status_change(order, status)
            .await
            .commit()
            .await
            .expect("commit");
    }

    /// The writes of [`TestDb::seed_status`] in a transaction that is not committed yet, which
    /// holds the order's row until it ends.
    pub async fn status_change(
        &self,
        order: OrderId,
        status: &str,
    ) -> sqlx::Transaction<'static, sqlx::Postgres> {
        let mut tx = self.worker.begin().await.expect("begin");
        let (app, old_status, sequence, record): (Db<AppId>, String, i64, Option<i64>) =
            sqlx::query_as(
                "UPDATE orders SET status = $2::order_status, sequence = sequence + 1 \
                 WHERE id = $1 \
                 RETURNING app_id, old.status::text, new.sequence, payment_record_id",
            )
            .bind(Db(order))
            .bind(status)
            .fetch_one(&mut *tx)
            .await
            .expect("order update");
        sqlx::query(
            "INSERT INTO order_history (app_id, order_id, sequence, event, old_status, \
                 new_status, payment_record_id, block_number) \
             VALUES ($1, $2, $3, 'status_change', $4::order_status, $5::order_status, $6, $7)",
        )
        .bind(Db(app.0))
        .bind(Db(order))
        .bind(sequence)
        .bind(&old_status)
        .bind(status)
        .bind(record)
        .bind(SEEDED_BLOCK)
        .execute(&mut *tx)
        .await
        .expect("history");
        sqlx::query(
            "INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
             VALUES ($1, $2, $3, $4, $5::message_kind, '{}')",
        )
        .bind(Uuid::now_v7())
        .bind(Db(app.0))
        .bind(Db(order))
        .bind(sequence)
        .bind(status)
        .execute(&mut *tx)
        .await
        .expect("message");
        tx
    }

    /// Moves `order`, an `unsafe` one, back to waiting as another session would, as the superuser:
    /// drops the payment record it points at, then writes the update, its history row, and its
    /// `reversed` message.
    pub async fn reverse(&self, order: OrderId) {
        let mut tx = self.superuser.begin().await.expect("begin");
        let (app, sequence, record): (Db<AppId>, i64, i64) = sqlx::query_as(
            "SELECT app_id, sequence + 1, payment_record_id FROM orders WHERE id = $1",
        )
        .bind(Db(order))
        .fetch_one(&mut *tx)
        .await
        .expect("unsafe order");
        sqlx::query("UPDATE payment_records SET dropped_at = now() WHERE id = $1")
            .bind(record)
            .execute(&mut *tx)
            .await
            .expect("drop");
        sqlx::query(
            "UPDATE orders SET status = 'waiting', sequence = $2, payment_record_id = NULL, \
                 payer = NULL WHERE id = $1",
        )
        .bind(Db(order))
        .bind(sequence)
        .execute(&mut *tx)
        .await
        .expect("reverse");
        sqlx::query(
            "INSERT INTO order_history (app_id, order_id, sequence, event, old_status, \
                 new_status, payment_record_id) \
             VALUES ($1, $2, $3, 'status_change', 'unsafe', 'waiting', $4)",
        )
        .bind(Db(app.0))
        .bind(Db(order))
        .bind(sequence)
        .bind(record)
        .execute(&mut *tx)
        .await
        .expect("history");
        sqlx::query(
            "INSERT INTO messages (event_id, app_id, order_id, sequence, kind, body) \
             VALUES ($1, $2, $3, $4, 'reversed', '{}')",
        )
        .bind(Uuid::now_v7())
        .bind(Db(app.0))
        .bind(Db(order))
        .bind(sequence)
        .execute(&mut *tx)
        .await
        .expect("message");
        tx.commit().await.expect("commit");
    }

    /// Whether checkout contract row `contract` is marked retired.
    pub async fn is_retired(&self, contract: i64) -> bool {
        sqlx::query_scalar("SELECT retired_at IS NOT NULL FROM checkout_contracts WHERE id = $1")
            .bind(contract)
            .fetch_one(&self.superuser)
            .await
            .expect("checkout contract")
    }

    /// Marks payment record `record` not applied, as a reader that stored it and stopped before
    /// it applied it leaves it.
    pub async fn unapply(&self, record: i64) {
        sqlx::query("UPDATE payment_records SET applied_at = NULL WHERE id = $1")
            .bind(record)
            .execute(&self.superuser)
            .await
            .expect("unapply");
    }
}
