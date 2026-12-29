//! Each due order's `paidBy` answer at the usable safe block stands alone. An answer that is not
//! exactly the ABI encoding of one address, such as an empty one or the zero address with more
//! bytes after it, raises `stored_payer_unreadable`, and a call a provider answers with an error of
//! its own raises `provider_unreachable`. Either keeps that order waiting in that poll and never
//! reads as "no payer", while every other due order of the poll goes on, and the expiry step's
//! position moves past the order, so it holds no later order back.

use std::collections::BTreeSet;

use honist_chain::MAX_ORDERS_PER_STEP;
use honist_checkout::{Deadline, OrderId};
use serde_json::{Value, json};

use crate::hidden_payment::{leave_out_payment_logs, store_without_payment};
use crate::support::alerts::{Alerts, Raised};
use crate::support::checkout::is_paid_by;
use crate::support::orders::Order;
use crate::support::proxy::Proxy;
use crate::support::shop::{InUse, Shop, names};

/// A JSON-RPC server error code, as a provider answers a call it cannot serve.
const SERVER_ERROR_CODE: i64 = -32_000;
/// The message of the error a provider answers a `paidBy` call with.
const REFUSED: &str = "the node refuses this call";
/// The answer of a call to an address without code, which does not decode as an address.
const EMPTY_ANSWER: &str = "0x";
/// The bytes of one ABI word, which holds one address.
const WORD_BYTES: usize = 32;
/// The zero address with one more word after it: 64 bytes.
const WORD_MORE: Bad = Bad::Longer(WORD_BYTES);
/// The zero address with one more byte after it: 33 bytes.
const BYTE_MORE: Bad = Bad::Longer(1);
/// Polls with the bad answers in place before they turn readable: the first one past the deadline
/// and one more.
const BAD_POLLS: usize = 2;

/// How one provider answers the `paidBy` call of the order the test spoils.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bad {
    /// With `EMPTY_ANSWER`.
    Undecodable,
    /// With the ABI encoding of the zero address, which `paidBy` returns for an order id without a
    /// payer, followed by this many more zero bytes.
    Longer(usize),
    /// With an error of its own.
    Refused,
}

impl Bad {
    /// The bytes the provider answers with, as hex, or `None` when it answers with an error.
    fn answer(self) -> Option<String> {
        match self {
            Self::Undecodable => Some(EMPTY_ANSWER.to_owned()),
            Self::Longer(more) => Some(format!("0x{}", "00".repeat(WORD_BYTES + more))),
            Self::Refused => None,
        }
    }
}

/// How each provider answers the spoiled order's `paidBy` call: `None` as the chain says.
#[derive(Clone, Copy, Debug)]
struct Case {
    primary: Option<Bad>,
    secondary: Option<Bad>,
}

const NEITHER_DECODES: Case = Case {
    primary: Some(Bad::Undecodable),
    secondary: Some(Bad::Undecodable),
};
const PRIMARY_DOES_NOT_DECODE: Case = Case {
    primary: Some(Bad::Undecodable),
    secondary: None,
};
const SECONDARY_REFUSES: Case = Case {
    primary: None,
    secondary: Some(Bad::Refused),
};

/// Whether a call is the `paidBy` call of `order`: its call data holds the order id.
fn is_paid_by_of(method: &str, params: &Value, order: OrderId) -> bool {
    let id = order.as_uuid().simple().to_string();
    is_paid_by(method, params)
        && params[0]["data"]
            .as_str()
            .is_some_and(|data| data.contains(&id))
}

/// Makes `proxy` answer the `paidBy` call of every order of `orders` as `bad` says.
fn spoil(proxy: &Proxy, orders: BTreeSet<OrderId>, bad: Bad) {
    proxy.rewrite_answers(move |method, params, answer| {
        if !orders
            .iter()
            .any(|order| is_paid_by_of(method, params, *order))
        {
            return;
        }
        match bad.answer() {
            Some(bytes) => answer["result"] = json!(bytes),
            None => {
                let id = answer["id"].clone();
                *answer = json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": SERVER_ERROR_CODE, "message": REFUSED}});
            }
        }
    });
}

/// Spoils `order`'s `paidBy` answers as `case` says.
fn spoil_case(shop: &Shop, order: &Order, case: Case) {
    for (proxy, bad) in [
        (&shop.chain.primary, case.primary),
        (&shop.chain.secondary, case.secondary),
    ] {
        if let Some(bad) = bad {
            spoil(proxy, BTreeSet::from([order.id]), bad);
        }
    }
}

/// Checks that `raised` holds exactly the alerts of `case` for `order` at the usable safe block
/// `safe`, in provider order.
fn assert_alerts(shop: &Shop, raised: &[Raised], case: Case, order: &Order, safe: u64) {
    let expected: Vec<(&str, Bad)> = [("primary", case.primary), ("secondary", case.secondary)]
        .into_iter()
        .filter_map(|(provider, bad)| bad.map(|bad| (provider, bad)))
        .collect();
    assert_eq!(raised.len(), expected.len(), "{raised:?}");
    for (raised, (provider, bad)) in raised.iter().zip(expected) {
        assert_eq!(raised.field("provider"), provider, "{raised:?}");
        match bad.answer() {
            Some(bytes) => {
                assert_eq!(raised.name, "stored_payer_unreadable", "{raised:?}");
                assert_eq!(raised.field("order"), order.id.as_uuid().to_string());
                assert_eq!(raised.field("contract_id"), shop.checkout_row.to_string());
                assert_eq!(raised.field("contract"), shop.checkout.address.to_string());
                assert_eq!(raised.field("number"), safe.to_string());
                assert_eq!(raised.field("answer"), bytes);
            }
            None => {
                assert_eq!(raised.name, "provider_unreachable", "{raised:?}");
                assert!(raised.field("error").contains(REFUSED), "{raised:?}");
            }
        }
    }
}

/// Two due orders: `bad`, whose `paidBy` answers `case` spoils and which comes first in deadline
/// order, and `good`, with a deadline one second later. When `paid`, `bad` is paid through the real
/// checkout contract while both providers leave the payment's log out of their log answers by hash,
/// and the reader stores that block without the record and forgets its recheck. In the first poll
/// past both deadlines and the one after it, `good` expires in the first, and `bad` stays waiting
/// with the alerts of `case`. In the first poll in which both providers answer `paidBy` as the
/// chain says, `bad` expires, or when `paid`, the second fetch stores its payment and pays it, and
/// the finality step of that poll may finalize it, as the finalized level follows the head.
async fn one_spoiled_order_of_two(case: Case, paid: bool) {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let bad = shop.order_due().await;
    let mut later = shop.due_terms().await;
    later.deadline = Deadline::from_unix_seconds(bad.terms.deadline.unix_seconds() + 1);
    let good = shop.order_for(&later).await;
    let mut payment = None;
    if paid {
        leave_out_payment_logs(&shop.chain.primary);
        leave_out_payment_logs(&shop.chain.secondary);
        let paid = shop.pay(&bad).await;
        store_without_payment(&mut shop, &alerts, paid.block).await;
        shop.chain.primary.pass();
        shop.chain.secondary.pass();
        payment = Some(paid);
    }
    spoil_case(&shop, &bad, case);

    let mut safe = shop.pass_deadline(&good).await;
    for poll in 1..=BAD_POLLS {
        shop.reader().poll().await.expect("poll");
        assert_eq!(
            shop.db.order(good.id).await.status,
            "expired",
            "{case:?}: poll {poll}"
        );
        let state = shop.db.order(bad.id).await;
        assert_eq!(
            (state.status.as_str(), state.sequence),
            ("waiting", 0),
            "{case:?}: poll {poll}"
        );
        assert_alerts(&shop, &alerts.take(), case, &bad, safe);
        shop.chain.anvil.mine(1).await;
        safe += 1;
    }

    shop.chain.primary.pass();
    shop.chain.secondary.pass();
    shop.reader().poll().await.expect("poll");
    let state = shop.db.order(bad.id).await;
    let raised = alerts.take();
    if let Some(payment) = payment {
        let record = shop.record_of(payment.transaction).await;
        assert_eq!(state.payment_record_id, Some(record.id), "{case:?}");
        assert!(
            matches!(state.status.as_str(), "unsafe" | "finalized"),
            "{case:?}: {state:?}"
        );
        assert_eq!(
            names(&raised),
            vec!["stored_payer_without_payment_event"],
            "{case:?}"
        );
        assert_eq!(raised[0].field("found_on_second_fetch"), "true");
    } else {
        assert_eq!(
            (state.status.as_str(), state.sequence),
            ("expired", 1),
            "{case:?}"
        );
        assert_eq!(raised, vec![], "{case:?}");
    }
}

#[tokio::test]
async fn a_paid_by_answer_neither_provider_decodes_keeps_only_its_order_waiting() {
    one_spoiled_order_of_two(NEITHER_DECODES, false).await;
}

#[tokio::test]
async fn a_paid_by_answer_one_provider_does_not_decode_keeps_only_its_order_waiting() {
    one_spoiled_order_of_two(PRIMARY_DOES_NOT_DECODE, false).await;
}

#[tokio::test]
async fn a_paid_by_call_one_provider_refuses_keeps_only_its_order_waiting() {
    one_spoiled_order_of_two(SECONDARY_REFUSES, false).await;
}

#[tokio::test]
async fn a_paid_by_answer_neither_provider_decodes_never_expires_a_paid_order() {
    one_spoiled_order_of_two(NEITHER_DECODES, true).await;
}

#[tokio::test]
async fn a_paid_by_answer_one_provider_does_not_decode_never_expires_a_paid_order() {
    one_spoiled_order_of_two(PRIMARY_DOES_NOT_DECODE, true).await;
}

#[tokio::test]
async fn a_paid_by_call_one_provider_refuses_never_expires_a_paid_order() {
    one_spoiled_order_of_two(SECONDARY_REFUSES, true).await;
}

#[tokio::test]
async fn a_paid_by_answer_a_word_too_long_on_the_primary_keeps_only_its_order_waiting() {
    let case = Case {
        primary: Some(WORD_MORE),
        secondary: None,
    };
    one_spoiled_order_of_two(case, false).await;
}

#[tokio::test]
async fn a_paid_by_answer_a_word_too_long_on_the_secondary_keeps_only_its_order_waiting() {
    let case = Case {
        primary: None,
        secondary: Some(WORD_MORE),
    };
    one_spoiled_order_of_two(case, false).await;
}

#[tokio::test]
async fn a_paid_by_answer_a_word_too_long_on_both_providers_keeps_only_its_order_waiting() {
    let case = Case {
        primary: Some(WORD_MORE),
        secondary: Some(WORD_MORE),
    };
    one_spoiled_order_of_two(case, false).await;
}

#[tokio::test]
async fn a_paid_by_answer_a_byte_too_long_on_the_primary_keeps_only_its_order_waiting() {
    let case = Case {
        primary: Some(BYTE_MORE),
        secondary: None,
    };
    one_spoiled_order_of_two(case, false).await;
}

#[tokio::test]
async fn a_paid_by_answer_a_byte_too_long_on_the_secondary_keeps_only_its_order_waiting() {
    let case = Case {
        primary: None,
        secondary: Some(BYTE_MORE),
    };
    one_spoiled_order_of_two(case, false).await;
}

#[tokio::test]
async fn a_paid_by_answer_a_byte_too_long_on_both_providers_keeps_only_its_order_waiting() {
    let case = Case {
        primary: Some(BYTE_MORE),
        secondary: Some(BYTE_MORE),
    };
    one_spoiled_order_of_two(case, false).await;
}

#[tokio::test]
async fn a_paid_by_answer_a_word_too_long_on_both_providers_never_expires_a_paid_order() {
    let case = Case {
        primary: Some(WORD_MORE),
        secondary: Some(WORD_MORE),
    };
    one_spoiled_order_of_two(case, true).await;
}

#[tokio::test]
async fn a_paid_by_answer_a_byte_too_long_on_both_providers_never_expires_a_paid_order() {
    let case = Case {
        primary: Some(BYTE_MORE),
        secondary: Some(BYTE_MORE),
    };
    one_spoiled_order_of_two(case, true).await;
}

/// `MAX_ORDERS_PER_STEP` due orders whose `paidBy` answers neither provider decodes fill the
/// expiry step's first read, and one order more comes last in deadline order. The first poll past
/// the deadlines leaves every order waiting, and the step's position moves past the full read, so
/// the second poll expires the last order.
#[tokio::test]
async fn an_order_behind_a_full_step_of_unreadable_paid_by_answers_expires_within_two_polls() {
    const POLLS: usize = 2;
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let terms = shop.due_terms().await;
    let mut spoiled = BTreeSet::new();
    for _ in 0..MAX_ORDERS_PER_STEP {
        let mut next = shop.terms().await;
        next.deadline = terms.deadline;
        spoiled.insert(shop.order_for(&next).await.id);
    }
    let mut later = shop.terms().await;
    later.deadline = Deadline::from_unix_seconds(terms.deadline.unix_seconds() + 1);
    let last = shop.order_for(&later).await;
    spoil(&shop.chain.primary, spoiled.clone(), Bad::Undecodable);
    spoil(&shop.chain.secondary, spoiled.clone(), Bad::Undecodable);
    shop.pass_deadline(&last).await;

    let mut statuses = Vec::new();
    for _ in 0..POLLS {
        shop.reader().poll().await.expect("poll");
        statuses.push(shop.db.order(last.id).await.status);
        let raised = alerts.take();
        let unreadable: BTreeSet<String> = raised
            .iter()
            .filter(|raised| raised.name == "stored_payer_unreadable")
            .map(|raised| raised.field("order").to_owned())
            .collect();
        assert!(
            raised
                .iter()
                .all(|raised| raised.name == "stored_payer_unreadable"),
            "{raised:?}"
        );
        assert!(
            unreadable.is_empty() || unreadable.len() == spoiled.len(),
            "{unreadable:?}"
        );
    }
    assert_eq!(statuses, vec!["waiting", "expired"]);
    for order in &spoiled {
        assert_eq!(shop.db.order(*order).await.status, "waiting");
    }
}
