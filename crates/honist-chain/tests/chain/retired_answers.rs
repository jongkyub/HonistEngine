//! Each checkout contract row's `retired()` answer at the usable safe block stands alone. The reader
//! asks only the rows whose `deployed_block` is at or below the usable safe block's number, as a
//! contract has no code before the block it was deployed in. An answer that is not exactly the ABI
//! encoding of one `bool`, such as an empty one or true with more bytes after it, raises
//! `checkout_contract_unreadable` and a call that fails raises `provider_unreachable`; either leaves
//! that row as it is in that poll, while the order id used with other terms, the expiry for the
//! deadline, and the mark of every other row go on.

use alloy_primitives::{Address, B256};
use serde_json::json;

use crate::order_id_used::other_terms;
use crate::support::CHAIN;
use crate::support::alerts::{Alerts, Raised};
use crate::support::checkout::{Checkout, Fake, is_retired_read, retired_reads};
use crate::support::orders::Order;
use crate::support::shop::{InUse, SAFE_LAG, Shop, names};

/// The address of a checkout contract row that holds no code at any block of the test's anvil.
const NO_CODE: Address = Address::repeat_byte(0x44);
/// A JSON-RPC server error code, as a provider answers a call it cannot serve.
const SERVER_ERROR_CODE: i64 = -32_000;
/// The message of the error the secondary answers one row's `retired()` call with.
const REFUSED: &str = "the node refuses this call";
/// The bytes of one ABI word, which holds one `bool`.
const WORD_BYTES: usize = 32;
/// One byte past the word.
const ONE_BYTE: usize = 1;

/// Work for each step at the `safe` level once the usable safe block is `late`: a waiting order
/// whose deadline `late`'s time is past, an order whose id the real checkout contract took with
/// other terms below `late`, and the real checkout contract retired on chain below `late`.
struct Work {
    due: Order,
    used: Order,
    late: u64,
}

/// Mines the blocks of [`Work`], `late` last.
async fn work(shop: &Shop) -> Work {
    let anvil = &shop.chain.anvil;
    let due = shop.order_due().await;
    let used = shop.order().await;
    shop.checkout.pay_terms(anvil, &other_terms(&used)).await;
    shop.checkout.retire(anvil).await;
    anvil
        .set_next_block_time(due.terms.deadline.unix_seconds() + 1)
        .await;
    anvil.mine(1).await;
    Work {
        due,
        used,
        late: anvil.head().await,
    }
}

/// The three steps did their work: the due order expired, the order whose id was used with other
/// terms expired, and the real checkout contract's row is marked retired.
async fn assert_worked(shop: &Shop, work: &Work) {
    assert_eq!(shop.db.order(work.due.id).await.status, "expired", "expiry");
    assert_eq!(
        shop.db.order(work.used.id).await.status,
        "expired",
        "the order id used with other terms"
    );
    assert!(
        shop.db.is_retired(shop.checkout_row).await,
        "the mark of the retired contract"
    );
}

/// How many `retired()` calls of `contract` each provider received, primary first.
fn asked(shop: &Shop, contract: Address) -> [usize; 2] {
    [&shop.chain.primary, &shop.chain.secondary]
        .map(|proxy| retired_reads(proxy.calls("eth_call"), contract).len())
}

fn forget_calls(shop: &Shop) {
    for proxy in [&shop.chain.primary, &shop.chain.secondary] {
        proxy.forget_calls();
    }
}

/// The hash of stored block `number`.
async fn stored_hash(shop: &Shop, number: u64) -> B256 {
    shop.db
        .stored(CHAIN)
        .await
        .iter()
        .find(|block| block.number == number)
        .expect("a stored block")
        .hash
}

/// A rotation adds a row whose contract is deployed in the block after `late`, so it has no code
/// at the usable safe block `late`. The reader does not ask it, the three steps go on, and nothing
/// is raised for it. Once the safe level reaches its `deployed_block`, the reader asks it.
#[tokio::test]
async fn a_row_deployed_above_the_safe_block_is_not_asked_and_stops_no_step() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let work = work(&shop).await;
    let rotated = Fake::deploy(&shop.chain.anvil, &shop.checkout, &[]).await;
    assert_eq!(rotated.deployed, work.late + 1);
    let rotated_row = shop
        .db
        .add_contract(CHAIN, rotated.address, rotated.deployed)
        .await;
    shop.chain.anvil.mine(SAFE_LAG - 1).await;
    forget_calls(&shop);
    shop.poll().await;
    assert_eq!(asked(&shop, rotated.address), [0, 0]);
    assert_eq!(asked(&shop, shop.checkout.address), [1, 1]);
    assert_eq!(asked(&shop, shop.fake.address), [1, 1]);
    assert_worked(&shop, &work).await;
    assert_eq!(
        names(&alerts.take()),
        vec![
            "order_id_used_with_other_terms",
            "checkout_contract_retired_on_chain"
        ]
    );

    forget_calls(&shop);
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(asked(&shop, rotated.address), [1, 1]);
    assert!(!shop.db.is_retired(rotated_row).await);
    assert_eq!(alerts.take(), vec![]);
}

/// Two rows deployed in consecutive blocks. At the usable safe block whose number is the first
/// row's `deployed_block`, the reader asks the first row by that block's hash and not the second;
/// one block later it asks both.
#[tokio::test]
async fn a_row_is_asked_from_the_safe_block_of_its_deployed_block_on() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let at = Fake::deploy(&shop.chain.anvil, &shop.checkout, &[]).await;
    let above = Fake::deploy(&shop.chain.anvil, &shop.checkout, &[]).await;
    assert_eq!(above.deployed, at.deployed + 1);
    shop.db.add_contract(CHAIN, at.address, at.deployed).await;
    shop.db
        .add_contract(CHAIN, above.address, above.deployed)
        .await;
    // The head is `above.deployed`, so one block more makes `at.deployed` the usable safe block.
    shop.chain.anvil.mine(SAFE_LAG - 1).await;
    forget_calls(&shop);
    shop.poll().await;
    assert_eq!(asked(&shop, at.address), [1, 1]);
    assert_eq!(asked(&shop, above.address), [0, 0]);
    let reads = retired_reads(shop.chain.primary.calls("eth_call"), at.address);
    assert_eq!(
        reads[0][1],
        json!({"blockHash": stored_hash(&shop, at.deployed).await})
    );
    assert_eq!(alerts.take(), vec![]);

    forget_calls(&shop);
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert_eq!(asked(&shop, at.address), [1, 1]);
    assert_eq!(asked(&shop, above.address), [1, 1]);
    assert_eq!(alerts.take(), vec![]);
}

/// Checks one `checkout_contract_unreadable` alert of `provider` for row `row`, whose address is
/// `contract`, at `number`, with `answer`.
fn assert_unreadable(
    raised: &Raised,
    row: i64,
    contract: Address,
    number: u64,
    provider: &str,
    answer: &str,
) {
    assert_eq!(raised.name, "checkout_contract_unreadable", "{raised:?}");
    assert_eq!(raised.field("chain"), CHAIN.get().to_string());
    assert_eq!(raised.field("contract_id"), row.to_string());
    assert_eq!(raised.field("contract"), contract.to_string());
    assert_eq!(raised.field("number"), number.to_string());
    assert_eq!(raised.field("provider"), provider);
    assert_eq!(raised.field("answer"), answer);
}

/// A row whose `deployed_block` lies below the usable safe block while its address holds no code
/// there: both providers answer its `retired()` with `0x`. The three steps go on for the other
/// rows, each provider's answer raises `checkout_contract_unreadable`, no `provider_unreachable`
/// is raised, and the row is not marked.
#[tokio::test]
async fn a_row_without_code_at_the_safe_block_raises_its_alert_and_stops_no_step() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let work = work(&shop).await;
    let row = shop
        .db
        .add_contract(CHAIN, NO_CODE, shop.checkout.deployed)
        .await;
    shop.chain.anvil.mine(SAFE_LAG).await;
    shop.poll().await;
    assert_worked(&shop, &work).await;
    assert!(!shop.db.is_retired(row).await);
    let raised = alerts.take();
    assert_eq!(
        names(&raised),
        vec![
            "order_id_used_with_other_terms",
            "checkout_contract_unreadable",
            "checkout_contract_unreadable",
            "checkout_contract_retired_on_chain"
        ]
    );
    assert_unreadable(&raised[1], row, NO_CODE, work.late, "primary", "0x");
    assert_unreadable(&raised[2], row, NO_CODE, work.late, "secondary", "0x");
}

/// The real checkout contract is not retired on chain, and each provider of `spoiled` answers its
/// `retired()` with the ABI encoding of true followed by `more` zero bytes. No row is marked, each
/// spoiled provider raises `checkout_contract_unreadable` with what it answered, in provider order,
/// and a due order expires in the same poll.
async fn a_true_with_more_bytes_marks_no_row(more: usize, spoiled: &[&str]) {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let due = shop.order_due().await;
    let contract = shop.checkout.address;
    let long = format!("0x{}01{}", "00".repeat(WORD_BYTES - 1), "00".repeat(more));
    for (name, proxy) in [
        ("primary", &shop.chain.primary),
        ("secondary", &shop.chain.secondary),
    ] {
        if !spoiled.contains(&name) {
            continue;
        }
        let long = long.clone();
        proxy.rewrite(move |method, params, result| {
            if is_retired_read(method, params) && params[0]["to"] == json!(contract) {
                *result = json!(long);
            }
        });
    }
    let late = shop.pass_deadline(&due).await;
    shop.reader().poll().await.expect("poll");
    assert!(!shop.db.is_retired(shop.checkout_row).await);
    assert!(!shop.db.is_retired(shop.fake_row).await);
    assert_eq!(shop.db.order(due.id).await.status, "expired");
    let raised = alerts.take();
    assert_eq!(raised.len(), spoiled.len(), "{raised:?}");
    for (raised, provider) in raised.iter().zip(spoiled) {
        assert_unreadable(raised, shop.checkout_row, contract, late, provider, &long);
    }
}

#[tokio::test]
async fn a_retired_answer_a_word_too_long_on_both_providers_marks_no_row() {
    a_true_with_more_bytes_marks_no_row(WORD_BYTES, &["primary", "secondary"]).await;
}

#[tokio::test]
async fn a_retired_answer_a_word_too_long_on_the_primary_marks_no_row() {
    a_true_with_more_bytes_marks_no_row(WORD_BYTES, &["primary"]).await;
}

#[tokio::test]
async fn a_retired_answer_a_byte_too_long_on_both_providers_marks_no_row() {
    a_true_with_more_bytes_marks_no_row(ONE_BYTE, &["primary", "secondary"]).await;
}

#[tokio::test]
async fn a_retired_answer_a_byte_too_long_on_the_secondary_marks_no_row() {
    a_true_with_more_bytes_marks_no_row(ONE_BYTE, &["secondary"]).await;
}

/// Both checkout contracts are retired on chain, and the secondary answers the `retired()` call of
/// the first with an error while the primary answers true. The first row stays unmarked in that
/// poll, with `provider_unreachable` for the secondary, and the second row is marked. The first
/// poll in which both answer true marks the first row.
#[tokio::test]
async fn a_failed_call_for_one_row_leaves_that_row_and_marks_the_others() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let anvil = &shop.chain.anvil;
    let second = Checkout::deploy(anvil, CHAIN).await;
    let second_row = shop
        .db
        .add_contract(CHAIN, second.address, second.deployed)
        .await;
    let first = shop.checkout.address;
    shop.chain
        .secondary
        .rewrite_answers(move |method, params, answer| {
            if is_retired_read(method, params) && params[0]["to"] == json!(first) {
                *answer = json!({
                    "jsonrpc": "2.0",
                    "id": answer["id"].clone(),
                    "error": {"code": SERVER_ERROR_CODE, "message": REFUSED},
                });
            }
        });
    shop.checkout.retire(anvil).await;
    second.retire(anvil).await;
    anvil.mine(SAFE_LAG).await;
    shop.poll().await;
    assert!(!shop.db.is_retired(shop.checkout_row).await);
    assert!(shop.db.is_retired(second_row).await);
    let raised = alerts.take();
    assert_eq!(
        names(&raised),
        vec!["provider_unreachable", "checkout_contract_retired_on_chain"]
    );
    assert_eq!(raised[0].field("provider"), "secondary");
    assert!(raised[0].field("error").contains(REFUSED), "{raised:?}");
    assert_eq!(raised[1].field("contract_id"), second_row.to_string());

    shop.chain.secondary.pass();
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert!(shop.db.is_retired(shop.checkout_row).await);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["checkout_contract_retired_on_chain"]);
    assert_eq!(
        raised[0].field("contract_id"),
        shop.checkout_row.to_string()
    );
}
