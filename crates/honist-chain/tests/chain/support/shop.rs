//! One app selling through one chain: the real checkout contract and its token, the fake checkout
//! contract, an app whose payout wallet is the receiver, and a running reader. Exactly one of the
//! two contract rows is in use, as the database allows one per chain, so orders are signed for
//! that row. The reader reads the logs of both rows.

use alloy_primitives::B256;
use honist_chain::ChainReader;
use honist_checkout::{CheckoutDeployment, Deadline, OrderTerms};
use honist_db::AppId;

use super::alerts::Raised;
use super::anvil::FAR_FINALIZED;
use super::checkout::{Checkout, Fake, Payment, Run, order_paid, paying_transfer};
use super::orders::{Order, Record};
use super::{CHAIN, TestChain, TestDb, poll_until_idle};

/// anvil's slots in an epoch on a chain whose `safe` and `finalized` levels move: the safe block
/// is the head minus `SAFE_LAG`, and the finalized block the head minus `FINALIZED_LAG`.
pub const SLOTS_IN_AN_EPOCH: u64 = 2;
pub const SAFE_LAG: u64 = SLOTS_IN_AN_EPOCH;
pub const FINALIZED_LAG: u64 = 2 * SLOTS_IN_AN_EPOCH;
/// How far after the newest block's time an order of [`Shop::order_due`] has its deadline: room
/// for the blocks a test mines before it moves the chain's time past the deadline.
pub const DUE_AFTER_SECONDS: u64 = 100;

/// Which contract row orders are signed for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InUse {
    Checkout,
    Fake,
}

pub struct Shop {
    pub db: TestDb,
    pub chain: TestChain,
    pub checkout: Checkout,
    pub fake: Fake,
    pub app: AppId,
    /// The checkout contract row of the real contract.
    pub checkout_row: i64,
    /// The checkout contract row of the fake.
    pub fake_row: i64,
    pub in_use: InUse,
    /// `None` between `stop` and `restart`.
    reader: Option<ChainReader>,
}

impl Shop {
    /// Opens a shop on a chain whose finalized block stays at genesis.
    pub async fn open(in_use: InUse) -> Self {
        Self::open_with(in_use, FAR_FINALIZED).await
    }

    /// Opens a shop on a chain whose finalized block is the head minus `2 * slots_in_an_epoch`,
    /// and stores every block mined so far.
    pub async fn open_with(in_use: InUse, slots_in_an_epoch: u64) -> Self {
        let db = TestDb::new().await;
        let chain = TestChain::start(CHAIN, slots_in_an_epoch).await;
        let checkout = Checkout::deploy(&chain.anvil, CHAIN).await;
        let fake = Fake::deploy(&chain.anvil, &checkout, &[checkout.token]).await;
        let checkout_row = db
            .add_contract(CHAIN, checkout.address, checkout.deployed)
            .await;
        let fake_row = db.add_contract(CHAIN, fake.address, fake.deployed).await;
        db.add_token(CHAIN, checkout.token).await;
        db.verify(match in_use {
            InUse::Checkout => checkout_row,
            InUse::Fake => fake_row,
        })
        .await;
        let app = db.add_app(checkout.receiver).await;
        let mut reader = db.start_reader(&chain).await.expect("start");
        poll_until_idle(&mut reader).await;
        Self {
            db,
            chain,
            checkout,
            fake,
            app,
            checkout_row,
            fake_row,
            in_use,
            reader: Some(reader),
        }
    }

    /// The deployment orders are signed for.
    pub fn deployment(&self) -> CheckoutDeployment {
        match self.in_use {
            InUse::Checkout => self.checkout.deployment(),
            InUse::Fake => self.fake.deployment(CHAIN),
        }
    }

    fn row(&self) -> i64 {
        match self.in_use {
            InUse::Checkout => self.checkout_row,
            InUse::Fake => self.fake_row,
        }
    }

    /// New terms of `AMOUNT` of the token to the payout wallet, with a deadline an hour on.
    pub async fn terms(&self) -> OrderTerms {
        self.checkout.terms(&self.chain.anvil).await
    }

    /// A new purchase with new terms.
    pub async fn order(&self) -> Order {
        let terms = self.terms().await;
        self.order_for(&terms).await
    }

    /// A purchase of `terms`.
    pub async fn order_for(&self, terms: &OrderTerms) -> Order {
        self.db
            .create_order(self.app, self.row(), &self.deployment(), terms)
            .await
    }

    /// Opens a shop on a chain whose `safe` and `finalized` levels follow the head.
    pub async fn open_moving(in_use: InUse) -> Self {
        Self::open_with(in_use, SLOTS_IN_AN_EPOCH).await
    }

    /// New terms whose deadline is `DUE_AFTER_SECONDS` after the newest block's time.
    pub async fn due_terms(&self) -> OrderTerms {
        let anvil = &self.chain.anvil;
        let newest = anvil.block(anvil.head().await).await;
        let mut terms = self.terms().await;
        terms.deadline = Deadline::from_unix_seconds(newest.time + DUE_AFTER_SECONDS);
        terms
    }

    /// A new purchase of [`Shop::due_terms`].
    pub async fn order_due(&self) -> Order {
        let terms = self.due_terms().await;
        self.order_for(&terms).await
    }

    /// Mines a block one second past `order`'s deadline, then `SAFE_LAG` more, so the safe block
    /// is the first block past the deadline. Returns that block's number.
    pub async fn pass_deadline(&self, order: &Order) -> u64 {
        let anvil = &self.chain.anvil;
        anvil
            .set_next_block_time(order.terms.deadline.unix_seconds() + 1)
            .await;
        anvil.mine(1).await;
        let late = anvil.head().await;
        anvil.mine(SAFE_LAG).await;
        late
    }

    /// Polls until a poll leaves nothing more to read.
    pub async fn poll(&mut self) {
        poll_until_idle(self.reader()).await;
    }

    pub fn reader(&mut self) -> &mut ChainReader {
        self.reader.as_mut().expect("a running reader")
    }

    /// Takes the running reader out of the shop, to run it on its own.
    pub fn take_reader(&mut self) -> ChainReader {
        self.reader.take().expect("a running reader")
    }

    /// The database and the reader at once, for a change made while a poll is held.
    pub fn db_and_reader(&mut self) -> (&TestDb, &mut ChainReader) {
        (&self.db, self.reader.as_mut().expect("a running reader"))
    }

    /// Stops the reader, as a crash or a deploy does, and starts a new one once the stopped one has
    /// given up the chain's lock.
    pub async fn restart(&mut self) {
        self.reader = None;
        self.reader = Some(self.db.start_reader_when_free(&self.chain).await);
    }

    /// Pays `order` through the real checkout contract.
    pub async fn pay(&self, order: &Order) -> Payment {
        self.checkout
            .pay_terms(&self.chain.anvil, &order.terms)
            .await
    }

    /// Pays `order` through the fake: its `OrderPaid` log, then the transfer that pays it.
    pub async fn fake_pay(&self, order: &Order) -> Run {
        let payer = self.checkout.payer;
        self.fake
            .run(
                &self.chain.anvil,
                vec![
                    order_paid(&order.terms, payer),
                    paying_transfer(&order.terms, payer),
                ],
            )
            .await
    }

    /// Emits `order`'s `OrderPaid` log through the fake, with no transfer: a held payment.
    pub async fn fake_held(&self, order: &Order) -> Run {
        self.fake
            .run(
                &self.chain.anvil,
                vec![order_paid(&order.terms, self.checkout.payer)],
            )
            .await
    }

    /// The live payment record of transaction `transaction`.
    pub async fn record_of(&self, transaction: B256) -> Record {
        let records: Vec<Record> = self
            .db
            .records(CHAIN)
            .await
            .into_iter()
            .filter(|record| record.transaction == transaction && !record.dropped)
            .collect();
        assert_eq!(records.len(), 1, "{records:?}");
        records[0].clone()
    }
}

/// The names of `raised`, in order.
pub fn names(raised: &[Raised]) -> Vec<&str> {
    raised.iter().map(|raised| raised.name.as_str()).collect()
}
