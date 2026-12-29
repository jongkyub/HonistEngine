//! Payment records as pure steps over what the reader already holds: the records of one block from
//! its logs, the token transfer each record takes, what a live record means for the order that
//! holds its order id, and what the drop of an order's own record decides for that order. No step
//! here reads the database or a provider.

use alloy_primitives::{B256, LogData, U256};
use alloy_sol_types::abi::AbiDecoderConfig;
use alloy_sol_types::{SolEvent, sol};
use honist_checkout::{ChainId, PaymentRecord, RETIRED_TOPIC0};
use honist_order::{ChainFact, OrderStatus};

use crate::alert::Alert;
use crate::facts::{BlockFacts, ChainLog};
use crate::store::{CheckoutRow, OrderRow, RecordRow};

sol! {
    /// The ERC-20 event a token emits for every movement of its tokens.
    event Transfer(address indexed from, address indexed to, uint256 value);
}

/// One payment record of a block, before it is stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NewRecord {
    /// The checkout contract row that emitted the `OrderPaid` log.
    pub contract_id: i64,
    pub transaction: B256,
    pub log_index: u64,
    pub payment: PaymentRecord,
    /// The terms digest of the log's fields under the emitting contract's domain.
    pub terms_digest: B256,
    /// The log index of the record's matching token transfer, `None` when its transaction holds
    /// none.
    pub transfer: Option<u64>,
}

/// What the checkout contract logs of one block give.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BlockLogs {
    /// One payment record per `OrderPaid` log, in log order.
    pub records: Vec<NewRecord>,
    /// An alert per checkout contract log that is neither an `OrderPaid` log nor a `Retired` log.
    pub unreadable: Vec<Alert>,
}

/// What the logs of `block` that a checkout contract row of `checkouts` emitted give: a payment
/// record per `OrderPaid` log, decoded with that row's deployment, each with its matching
/// transfer. A `Retired` log gives nothing: the reader reads a contract's retired state from the
/// contract at the usable safe block. Any other checkout contract log raises an alert. A token's
/// log is a transfer or nothing.
pub(crate) fn block_logs(
    chain: ChainId,
    block: &BlockFacts,
    checkouts: &[CheckoutRow],
) -> BlockLogs {
    let mut found = BlockLogs::default();
    for log in &block.logs {
        let Some(row) = checkouts
            .iter()
            .find(|row| row.deployment.contract == log.address)
        else {
            continue;
        };
        if log.topics.first() == Some(&RETIRED_TOPIC0) {
            continue;
        }
        let decoded = row
            .deployment
            .decode_order_paid(&alloy_log(log))
            .map_err(|error| error.to_string())
            .and_then(|payment| {
                // The database keeps only amounts above zero, and no order has amount zero.
                if payment.amount == U256::ZERO {
                    return Err("an OrderPaid log with amount 0".to_owned());
                }
                Ok(payment)
            });
        match decoded {
            Ok(payment) => {
                let transfer = matching_transfer(
                    &block.logs,
                    log.transaction_hash,
                    log.log_index,
                    &payment,
                    &found.records,
                );
                found.records.push(NewRecord {
                    contract_id: row.id,
                    transaction: log.transaction_hash,
                    log_index: log.log_index,
                    terms_digest: payment.terms_digest(),
                    payment,
                    transfer,
                });
            }
            Err(reason) => found.unreadable.push(Alert::UnreadableCheckoutLog {
                chain,
                number: block.number,
                log_index: log.log_index,
                contract: log.address,
                reason,
            }),
        }
    }
    found
}

/// The log index of the transfer that pays a payment: the first `Transfer` log of `logs` in the
/// payment's transaction, after its `OrderPaid` log at `log_index`, emitted by the payment's
/// token, that moves exactly the payment's amount from its payer to its receiver, and that no
/// record of `taken` took. Records take transfers in log order, so each transfer log counts for
/// one record only.
pub(crate) fn matching_transfer(
    logs: &[ChainLog],
    transaction: B256,
    log_index: u64,
    payment: &PaymentRecord,
    taken: &[NewRecord],
) -> Option<u64> {
    logs.iter()
        .find(|log| {
            log.transaction_hash == transaction
                && log.log_index > log_index
                && log.address == payment.token
                && !taken
                    .iter()
                    .any(|record| record.transfer == Some(log.log_index))
                && transfer(log).is_some_and(|moved| {
                    moved.from == payment.payer
                        && moved.to == payment.receiver
                        && moved.value == payment.amount
                })
        })
        .map(|log| log.log_index)
}

/// The `Transfer` event of `log`, when `log` is one as solc encodes it.
fn transfer(log: &ChainLog) -> Option<Transfer> {
    if log.topics.first() != Some(&Transfer::SIGNATURE_HASH) {
        return None;
    }
    let data = LogData::new_unchecked(log.topics.clone(), log.data.clone());
    Transfer::decode_log_data_with_config(&data, AbiDecoderConfig::new().strict(true)).ok()
}

fn alloy_log(log: &ChainLog) -> alloy_primitives::Log {
    alloy_primitives::Log::new_unchecked(log.address, log.topics.clone(), log.data.clone())
}

/// The facts of the order status grid that a payment record makes: a, b, d, e, f, and g.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PaymentFact {
    /// a: a matching payment record appears.
    Matching,
    /// b: the order's payment record is dropped and none other matches.
    Dropped,
    /// d: a live record of the order's own checkout contract, in a block at or below the usable
    /// safe block, carries the order's id with other terms.
    OrderIdUsed,
    /// e: both providers return the hash of the block of the order's payment record at that
    /// block's number, which is at or below the lower `finalized` number.
    Finalized,
    /// f: a second matching payment record appears while the order points at `first`.
    Second { first: RecordRow },
    /// g: a live record carries the order's terms without the matching transfer.
    Held,
}

impl PaymentFact {
    pub fn chain_fact(&self) -> ChainFact {
        match self {
            Self::Matching => ChainFact::MatchingPayment,
            Self::Dropped => ChainFact::PaymentDropped,
            Self::OrderIdUsed => ChainFact::OrderIdUsed,
            Self::Finalized => ChainFact::PaymentFinalized,
            Self::Second { .. } => ChainFact::SecondMatchingPayment,
            Self::Held => ChainFact::HeldPayment,
        }
    }
}

/// What a live payment record means for the order that holds its order id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Meaning<'a> {
    /// No order holds the record's order id. The record stays not applied, and the check of every
    /// poll tries it again.
    UnknownOrder,
    /// The order was signed for another checkout contract: an alert and no change.
    OtherContract(&'a OrderRow),
    /// The order's own contract with other terms: the order id used with other terms. The record
    /// stays not applied until its block is at or below the usable safe block, where the step of
    /// fact d applies it.
    OtherTerms,
    /// The record carries the order's terms, and makes this fact of the grid.
    Fact(&'a OrderRow, PaymentFact),
}

/// What live `record` means for `order`, the order with the record's order id if any, whose own
/// payment record is `current` if it has one. An order points only at a live record, so `current`
/// is live.
pub(crate) fn meaning<'a>(
    record: &RecordRow,
    order: Option<&'a OrderRow>,
    current: Option<&RecordRow>,
) -> Meaning<'a> {
    let Some(order) = order else {
        return Meaning::UnknownOrder;
    };
    if order.contract_id != record.contract_id {
        return Meaning::OtherContract(order);
    }
    if !carries_terms(record, order) {
        return Meaning::OtherTerms;
    }
    if !record.has_transfer {
        return Meaning::Fact(order, PaymentFact::Held);
    }
    match current {
        Some(first) if first.id != record.id => Meaning::Fact(
            order,
            PaymentFact::Second {
                first: first.clone(),
            },
        ),
        Some(_) | None => Meaning::Fact(order, PaymentFact::Matching),
    }
}

/// Whether `record` carries `order`'s terms: it comes from the checkout contract the order was
/// signed for, and its terms digest equals the order's.
pub(crate) fn carries_terms(record: &RecordRow, order: &OrderRow) -> bool {
    record.contract_id == order.contract_id && record.terms_digest == order.terms_digest
}

/// Whether a record that matches `order` in a block of time `block_time` lies past the order's
/// deadline. The contract refuses such a payment, so one that matches alerts the operator.
pub(crate) fn is_late(block_time: u64, order: &OrderRow) -> bool {
    !order.deadline.admits(block_time)
}

/// What a reorg recovery decides for an order whose own payment record it dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    /// The order's own record is live: nothing to decide.
    Keep,
    /// The order points at this live record that matches it, with a history row for the drop and
    /// no message.
    MoveTo(RecordRow),
    /// The grid's fact b.
    Dropped,
}

/// What the drop of `status`'s order's own payment record decides, given whether that record is
/// live now and the earliest live record that matches the order. An order never moves to another
/// record while its own record is live, and an `unsafe` order never goes back to waiting while a
/// live record matches it. A finalized order is the grid's finalized/b cell whatever else matches:
/// the app was told that its payment is final.
pub(crate) fn decide(status: OrderStatus, own_live: bool, earliest: Option<RecordRow>) -> Decision {
    if own_live {
        return Decision::Keep;
    }
    match status {
        OrderStatus::Unsafe => earliest.map_or(Decision::Dropped, Decision::MoveTo),
        OrderStatus::Waiting | OrderStatus::Finalized | OrderStatus::Expired => Decision::Dropped,
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, B256, U256};
    use alloy_sol_types::SolEvent;
    use honist_checkout::{Amount, ChainId, CheckoutDeployment, Deadline, OrderId};
    use honist_db::AppId;
    use honist_order::OrderStatus;

    use super::*;

    const CHAIN: ChainId = ChainId::new(84532);
    const CONTRACT_ID: i64 = 1;
    const TX: B256 = B256::repeat_byte(0x01);
    const OTHER_TX: B256 = B256::repeat_byte(0x02);
    const CHECKOUT: Address = Address::repeat_byte(0xc0);
    const TOKEN: Address = Address::repeat_byte(0x70);
    const PAYER: Address = Address::repeat_byte(0x0a);
    const RECEIVER: Address = Address::repeat_byte(0x0b);
    const OTHER: Address = Address::repeat_byte(0x0e);
    const AMOUNT: u64 = 1_000_000;

    fn payment() -> PaymentRecord {
        PaymentRecord {
            deployment: CheckoutDeployment {
                chain_id: CHAIN,
                contract: CHECKOUT,
                signer: OTHER,
            },
            order_id: OrderId::from_uuid(uuid::Uuid::nil()),
            payer: PAYER,
            receiver: RECEIVER,
            token: TOKEN,
            amount: U256::from(AMOUNT),
            deadline: Deadline::from_unix_seconds(2_000),
        }
    }

    fn transfer_log(
        token: Address,
        from: Address,
        to: Address,
        value: u64,
        tx: B256,
        index: u64,
    ) -> ChainLog {
        let data = Transfer {
            from,
            to,
            value: U256::from(value),
        }
        .encode_log_data();
        ChainLog {
            address: token,
            topics: data.topics().to_vec(),
            data: data.data,
            transaction_hash: tx,
            log_index: index,
        }
    }

    fn paying(index: u64) -> ChainLog {
        transfer_log(TOKEN, PAYER, RECEIVER, AMOUNT, TX, index)
    }

    sol! {
        event OrderPaid(
            bytes16 indexed orderId,
            address indexed payer,
            address indexed receiver,
            address token,
            uint256 amount,
            uint64 deadline
        );
    }

    fn order_paid_log(amount: u64, index: u64) -> ChainLog {
        let pay = payment();
        let data = OrderPaid {
            orderId: pay.order_id.to_bytes16(),
            payer: pay.payer,
            receiver: pay.receiver,
            token: pay.token,
            amount: U256::from(amount),
            deadline: pay.deadline.unix_seconds(),
        }
        .encode_log_data();
        ChainLog {
            address: CHECKOUT,
            topics: data.topics().to_vec(),
            data: data.data,
            transaction_hash: TX,
            log_index: index,
        }
    }

    /// One block with, in log order: a token transfer before the payment, the payment, a log of
    /// an address that is no checkout contract row, a `Retired` log, which gives nothing, a log of
    /// another event, an `OrderPaid` log with amount 0, an `OrderPaid` log with a byte too many,
    /// and the transfer that pays the payment.
    #[test]
    fn a_block_gives_one_record_per_order_paid_log_and_an_alert_per_other_checkout_log() {
        let checkouts = [CheckoutRow {
            id: CONTRACT_ID,
            deployment: payment().deployment,
            deployed_block: 1,
        }];
        let stranger = ChainLog {
            address: OTHER,
            ..order_paid_log(AMOUNT, 2)
        };
        let retired = ChainLog {
            topics: vec![RETIRED_TOPIC0],
            data: Default::default(),
            ..order_paid_log(AMOUNT, 3)
        };
        let mut other_event = order_paid_log(AMOUNT, 4);
        other_event.topics[0] = B256::repeat_byte(0x99);
        let mut too_long = order_paid_log(AMOUNT, 6);
        too_long.data = [too_long.data.to_vec(), vec![0]].concat().into();
        let block = BlockFacts {
            number: 10,
            hash: B256::repeat_byte(0xbb),
            parent_hash: B256::repeat_byte(0xaa),
            time: 1_000,
            logs_bloom: Default::default(),
            logs: vec![
                paying(0),
                order_paid_log(AMOUNT, 1),
                stranger,
                retired,
                other_event,
                order_paid_log(0, 5),
                too_long,
                paying(7),
            ],
        };
        let BlockLogs {
            records,
            unreadable: alerts,
        } = block_logs(CHAIN, &block, &checkouts);
        assert_eq!(
            records,
            vec![NewRecord {
                contract_id: CONTRACT_ID,
                transaction: TX,
                log_index: 1,
                payment: payment(),
                terms_digest: payment().terms_digest(),
                transfer: Some(7),
            }]
        );
        let unreadable: Vec<u64> = alerts
            .iter()
            .map(|alert| {
                let Alert::UnreadableCheckoutLog {
                    log_index,
                    contract,
                    ..
                } = alert
                else {
                    panic!("{alert:?}");
                };
                assert_eq!(*contract, CHECKOUT);
                *log_index
            })
            .collect();
        assert_eq!(unreadable, vec![4, 5, 6]);
    }

    /// The `OrderPaid` log sits at log index 1 of `TX`.
    #[test]
    fn a_transfer_matches_only_with_every_field_after_the_payment_in_its_transaction() {
        let pay = payment();
        assert_eq!(matching_transfer(&[paying(2)], TX, 1, &pay, &[]), Some(2));
        let wrong = [
            (
                "another token",
                transfer_log(OTHER, PAYER, RECEIVER, AMOUNT, TX, 2),
            ),
            (
                "another payer",
                transfer_log(TOKEN, OTHER, RECEIVER, AMOUNT, TX, 2),
            ),
            (
                "another receiver",
                transfer_log(TOKEN, PAYER, OTHER, AMOUNT, TX, 2),
            ),
            (
                "one unit less",
                transfer_log(TOKEN, PAYER, RECEIVER, AMOUNT - 1, TX, 2),
            ),
            (
                "one unit more",
                transfer_log(TOKEN, PAYER, RECEIVER, AMOUNT + 1, TX, 2),
            ),
            (
                "another transaction",
                transfer_log(TOKEN, PAYER, RECEIVER, AMOUNT, OTHER_TX, 2),
            ),
            ("before the payment", paying(0)),
            ("at the payment's own index", paying(1)),
        ];
        for (name, log) in wrong {
            assert_eq!(matching_transfer(&[log], TX, 1, &pay, &[]), None, "{name}");
        }
        let mut other_event = paying(2);
        other_event.topics[0] = B256::repeat_byte(0x99);
        assert_eq!(matching_transfer(&[other_event], TX, 1, &pay, &[]), None);
    }

    #[test]
    fn a_transfer_another_record_took_does_not_match_again() {
        let pay = payment();
        let taken = NewRecord {
            contract_id: CONTRACT_ID,
            transaction: TX,
            log_index: 0,
            payment: pay,
            terms_digest: B256::ZERO,
            transfer: Some(2),
        };
        let logs = [paying(2), paying(3)];
        assert_eq!(
            matching_transfer(&logs, TX, 1, &pay, std::slice::from_ref(&taken)),
            Some(3)
        );
        assert_eq!(matching_transfer(&logs[..1], TX, 1, &pay, &[taken]), None);
    }

    /// A `Transfer` log is three topics and one 32-byte word of data, as solc encodes it.
    #[test]
    fn a_transfer_log_with_a_byte_more_data_does_not_match() {
        let pay = payment();
        let mut longer = paying(2);
        longer.data = [longer.data.to_vec(), vec![0]].concat().into();
        assert_eq!(matching_transfer(&[longer], TX, 1, &pay, &[]), None);
    }

    /// Three payments of one transaction share two transfers: the third finds none, whichever
    /// earlier record took each.
    #[test]
    fn a_transfer_that_any_earlier_record_took_does_not_match_again() {
        let pay = payment();
        let took = |log_index, transfer| NewRecord {
            contract_id: CONTRACT_ID,
            transaction: TX,
            log_index,
            payment: pay,
            terms_digest: B256::ZERO,
            transfer: Some(transfer),
        };
        let logs = [paying(2), paying(3)];
        assert_eq!(
            matching_transfer(&logs, TX, 1, &pay, &[took(0, 2), took(1, 3)]),
            None
        );
        assert_eq!(
            matching_transfer(&logs, TX, 1, &pay, &[took(0, 3), took(1, 2)]),
            None
        );
    }

    fn record(id: i64, has_transfer: bool) -> RecordRow {
        RecordRow {
            id,
            contract_id: CONTRACT_ID,
            block_number: 10,
            log_index: 0,
            transaction: TX,
            order_id: OrderId::from_uuid(uuid::Uuid::nil()),
            payer: PAYER,
            terms_digest: B256::repeat_byte(0xdd),
            has_transfer,
        }
    }

    fn order(status: OrderStatus) -> OrderRow {
        OrderRow {
            id: OrderId::from_uuid(uuid::Uuid::nil()),
            app: AppId::from_uuid(uuid::Uuid::nil()),
            kind: "purchase".to_owned(),
            user_id: "user".to_owned(),
            receiving_user_id: None,
            token_chain: CHAIN,
            token: TOKEN,
            amount: Amount::new(U256::from(AMOUNT)).expect("amount"),
            receiver: RECEIVER,
            deadline: Deadline::from_unix_seconds(1_000),
            status,
            request_id: "request".to_owned(),
            sequence: 0,
            contract_id: CONTRACT_ID,
            terms_digest: B256::repeat_byte(0xdd),
            payment_record_id: None,
            payer: None,
        }
    }

    #[test]
    fn a_record_means_its_fact_only_for_an_order_of_its_contract_and_terms() {
        let waiting = order(OrderStatus::Waiting);
        let first = record(1, true);
        let second = record(2, true);
        assert_eq!(meaning(&second, None, None), Meaning::UnknownOrder);
        let other_contract = OrderRow {
            contract_id: CONTRACT_ID + 1,
            ..waiting.clone()
        };
        assert_eq!(
            meaning(&second, Some(&other_contract), None),
            Meaning::OtherContract(&other_contract)
        );
        let other_terms = OrderRow {
            terms_digest: B256::repeat_byte(0xee),
            ..waiting.clone()
        };
        assert_eq!(
            meaning(&second, Some(&other_terms), None),
            Meaning::OtherTerms
        );
        assert_eq!(
            meaning(&record(2, false), Some(&waiting), Some(&first)),
            Meaning::Fact(&waiting, PaymentFact::Held)
        );
        assert_eq!(
            meaning(&second, Some(&waiting), None),
            Meaning::Fact(&waiting, PaymentFact::Matching)
        );
        assert_eq!(
            meaning(&second, Some(&waiting), Some(&second)),
            Meaning::Fact(&waiting, PaymentFact::Matching)
        );
        assert_eq!(
            meaning(&second, Some(&waiting), Some(&first)),
            Meaning::Fact(
                &waiting,
                PaymentFact::Second {
                    first: first.clone()
                }
            )
        );
    }

    /// The order's deadline is unix second 1000.
    #[test]
    fn a_record_is_late_only_in_a_block_after_the_deadline() {
        let order = order(OrderStatus::Waiting);
        assert!(!is_late(999, &order));
        assert!(!is_late(1_000, &order));
        assert!(is_late(1_001, &order));
    }

    #[test]
    fn a_drop_moves_or_reverses_only_an_unsafe_order_whose_own_record_is_dropped() {
        let other = record(2, true);
        for status in [
            OrderStatus::Waiting,
            OrderStatus::Unsafe,
            OrderStatus::Finalized,
            OrderStatus::Expired,
        ] {
            assert_eq!(
                decide(status, true, Some(other.clone())),
                Decision::Keep,
                "{status:?}"
            );
            assert_eq!(decide(status, true, None), Decision::Keep, "{status:?}");
            assert_eq!(decide(status, false, None), Decision::Dropped, "{status:?}");
        }
        assert_eq!(
            decide(OrderStatus::Unsafe, false, Some(other.clone())),
            Decision::MoveTo(other.clone())
        );
        assert_eq!(
            decide(OrderStatus::Finalized, false, Some(other)),
            Decision::Dropped
        );
    }
}
