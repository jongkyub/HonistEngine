//! The retired state of a checkout contract, read from the contract: in each poll that runs the
//! steps at the `safe` level, the reader calls `retired()` of every checkout contract row of the
//! chain not marked retired whose `deployed_block` is at or below the usable safe block, at that
//! block by its hash, on both providers. Both answer true: the reader marks the row retired in a
//! transaction of its own and raises `checkout_contract_retired_on_chain` once. The two answers
//! differ: `providers_disagree`, and the row stays as it is. `retired_answers` holds the rows
//! deployed above the usable safe block and the answers that are not a `bool`.

use alloy_primitives::{Address, B256};
use alloy_sol_types::SolCall;
use serde_json::{Value, json};

use crate::support::alerts::Alerts;
use crate::support::checkout::{abi, is_retired_read, retired_reads};
use crate::support::shop::{InUse, SAFE_LAG, Shop, names};
use crate::support::{CHAIN, OTHER_CHAIN, poll_held};

/// The address of a checkout contract row of another chain: no contract of the test's anvil.
const ELSEWHERE: Address = Address::repeat_byte(0x33);

/// What `retired()` of the real checkout contract returns at the head, read from anvil directly.
async fn retired_at_head(shop: &Shop) -> bool {
    let data = abi::ICheckout::retiredCall {}.abi_encode();
    let answer = shop
        .chain
        .anvil
        .rpc(
            "eth_call",
            json!([{
                "to": shop.checkout.address,
                "data": format!("0x{}", alloy_primitives::hex::encode(data)),
            }, "latest"]),
        )
        .await;
    answer != json!(B256::ZERO)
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

/// The contract is retired on chain. While the safe level is below the retiring block, the row
/// stays unmarked; the poll whose usable safe block is that block reads `retired()` by that
/// block's hash, marks the row, and raises one alert that names it. Later polls never read
/// `retired()` of the marked row again, and raise nothing.
#[tokio::test]
async fn a_contract_retired_on_chain_is_marked_once_the_safe_level_reaches_its_block() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let retired = shop.checkout.retire(&shop.chain.anvil).await;
    assert!(retired_at_head(&shop).await);
    for _ in 0..SAFE_LAG {
        shop.poll().await;
        assert!(!shop.db.is_retired(shop.checkout_row).await);
        assert_eq!(alerts.take(), vec![]);
        shop.chain.anvil.mine(1).await;
    }
    shop.chain.primary.forget_calls();
    shop.poll().await;
    assert!(shop.db.is_retired(shop.checkout_row).await);
    assert!(!shop.db.is_retired(shop.fake_row).await);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["checkout_contract_retired_on_chain"]);
    assert_eq!(
        raised[0].field("contract_id"),
        shop.checkout_row.to_string()
    );
    assert_eq!(
        raised[0].field("contract"),
        shop.checkout.address.to_string()
    );
    assert_eq!(raised[0].field("number"), retired.to_string());
    let reads = retired_reads(shop.chain.primary.calls("eth_call"), shop.checkout.address);
    assert_eq!(reads.len(), 1, "{reads:?}");
    let at = json!({"blockHash": stored_hash(&shop, retired).await});
    assert_eq!(reads[0][1], at);

    for _ in 0..SAFE_LAG {
        for proxy in [&shop.chain.primary, &shop.chain.secondary] {
            proxy.forget_calls();
        }
        shop.chain.anvil.mine(1).await;
        shop.poll().await;
        assert_eq!(alerts.take(), vec![]);
        for proxy in [&shop.chain.primary, &shop.chain.secondary] {
            let calls = proxy.calls("eth_call");
            assert_eq!(
                retired_reads(calls.clone(), shop.checkout.address),
                Vec::<Value>::new()
            );
            assert_eq!(retired_reads(calls, shop.fake.address).len(), 1);
        }
    }
}

/// The secondary answers `retired()` of the retired contract with false: no mark, and a
/// disagreement alert that names both answers. Once the two agree, the row is marked.
#[tokio::test]
async fn a_retired_answer_of_one_provider_alone_marks_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    let address = shop.checkout.address;
    shop.chain.secondary.rewrite(move |method, params, result| {
        if is_retired_read(method, params) && params[0]["to"] == json!(address) {
            *result = json!(B256::ZERO);
        }
    });
    let retired = shop.checkout.retire(&shop.chain.anvil).await;
    shop.chain.anvil.mine(SAFE_LAG).await;
    shop.poll().await;
    assert!(!shop.db.is_retired(shop.checkout_row).await);
    let raised = alerts.take();
    assert_eq!(names(&raised), vec!["providers_disagree"]);
    assert_eq!(
        raised[0].field("contract_id"),
        shop.checkout_row.to_string()
    );
    assert_eq!(raised[0].field("contract"), address.to_string());
    assert_eq!(raised[0].field("number"), retired.to_string());
    assert_eq!(raised[0].field("primary_retired"), "true");
    assert_eq!(raised[0].field("secondary_retired"), "false");

    shop.chain.secondary.pass();
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    assert!(shop.db.is_retired(shop.checkout_row).await);
    assert_eq!(
        names(&alerts.take()),
        vec!["checkout_contract_retired_on_chain"]
    );
}

/// A reorg replaces the block that holds the retiring transaction, without it, before the safe
/// level reaches that block: the row is never marked.
#[tokio::test]
async fn a_retire_a_reorg_removes_before_the_safe_level_marks_nothing() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    shop.checkout.retire(&shop.chain.anvil).await;
    shop.poll().await;
    shop.chain.anvil.reorg(1).await;
    assert!(!retired_at_head(&shop).await);
    for _ in 0..=SAFE_LAG {
        shop.chain.anvil.mine(1).await;
        shop.poll().await;
    }
    assert!(!shop.db.is_retired(shop.checkout_row).await);
    assert_eq!(alerts.take(), vec![]);
}

/// A checkout contract row of another chain: the reader never reads its `retired()`.
#[tokio::test]
async fn a_row_of_another_chain_is_not_asked() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    shop.db.add_contract(OTHER_CHAIN, ELSEWHERE, 1).await;
    shop.chain.primary.forget_calls();
    shop.chain.anvil.mine(1).await;
    shop.poll().await;
    let calls = shop.chain.primary.calls("eth_call");
    assert_eq!(retired_reads(calls.clone(), shop.checkout.address).len(), 1);
    assert_eq!(retired_reads(calls, ELSEWHERE), Vec::<Value>::new());
    assert_eq!(alerts.take(), vec![]);
}

/// Another session marks the row retired while the poll's `retired()` read is held: both providers
/// then answer true, the row is marked already, and the reader raises no alert.
#[tokio::test]
async fn a_row_another_session_marks_during_the_read_raises_no_alert() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    shop.checkout.retire(&shop.chain.anvil).await;
    shop.chain.anvil.mine(SAFE_LAG).await;
    let gate = shop.chain.hold(is_retired_read);
    let row = shop.checkout_row;
    let (db, reader) = shop.db_and_reader();
    poll_held(reader, &gate, db.retire(row)).await;
    shop.chain.primary.pass();
    shop.chain.secondary.pass();
    assert!(shop.db.is_retired(row).await);
    assert_eq!(alerts.take(), vec![]);
}

/// The reader's session ends right after it marks the row: the row is as it was, and the next
/// reader marks it and alerts once.
#[tokio::test]
async fn a_crash_right_after_the_mark_leaves_the_row_until_the_next_reader() {
    let (alerts, _guard) = Alerts::catch();
    let mut shop = Shop::open_moving(InUse::Checkout).await;
    shop.checkout.retire(&shop.chain.anvil).await;
    shop.chain.anvil.mine(SAFE_LAG).await;
    shop.db.crash_on_retire().await;
    shop.reader().poll().await.expect_err("the session ended");
    assert!(!shop.db.is_retired(shop.checkout_row).await);
    assert_eq!(alerts.take(), vec![]);

    shop.db.stop_crashing_on_retire().await;
    shop.restart().await;
    shop.poll().await;
    assert!(shop.db.is_retired(shop.checkout_row).await);
    assert_eq!(
        names(&alerts.take()),
        vec!["checkout_contract_retired_on_chain"]
    );
}
