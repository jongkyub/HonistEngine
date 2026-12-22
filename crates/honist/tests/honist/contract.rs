//! `honist contract add`: a signer that the chain does not confirm, or code other than this
//! release's checkout contract, leaves no row,
//! and so does a deployed block above the newest block of either provider;
//! a row that passes the checks of `docs/checkout-contract.md`, the receiver check's lifetime and
//! digest included, goes into use and the row in
//! use before it is retired, in one transaction; a row that fails a later check stays out of use,
//! and the command names the check. An engine that runs signs for no row put into use after its
//! start checks.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use alloy_primitives::{Address, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use honist_checkout::CheckoutDeployment;
use hyper::StatusCode;
use serde_json::json;
use tokio::time::Instant;

use crate::support::checkout::abi::ICheckout;
use crate::support::checkout::{self, Contract};
use crate::support::engine::{COMMAND_LIMIT, field, run_to_end};
use crate::support::hook::Hook;
use crate::support::proxy::{Behavior, Fault, Proxy, Read};
use crate::support::{CHAIN, Deployment, SOON, USDC, post_order, provider_url};

/// Prints the expected code hash of a deployment, from a forced build of the contract.
const EXPECTED_CODEHASH_SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../contracts/script/expected-codehash.sh"
);
/// The order id of the order terms the impostor test digests on both contracts.
const PROBE_ORDER_ID: u128 = 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10;
/// HTTP 201 Created: the API signed an order.
const SIGNED: u16 = 201;
/// Rounds of two `contract add` commands at once of two addresses, and as many of one address.
const CONCURRENT_ROUNDS: usize = 3;
/// How long each provider holds each `hashOrderTerms(probe)` read of two commands at once:
/// shorter than the engine's call bound, `PROVIDER_CALL_TIMEOUT` of 2 s.
const HELD_DIGEST_READ: Duration = Duration::from_millis(700);
/// How long each provider holds the read a test kills `contract add` in: shorter than the
/// engine's call bound of 2 s, so the read is still in flight when the kill comes.
const HELD_READ: Duration = Duration::from_millis(1500);
/// Base's chain id, which a provider of the wrong network reports.
const BASE: &str = "0x2105";
/// How long each provider holds each check read of the engine's start after the row's read, so a
/// `contract add` fits between the engine's read of the row and its last check.
const SLOW_READ: Duration = Duration::from_millis(800);
/// How often a test looks whether the engine has made a read.
const READ_POLL: Duration = Duration::from_millis(10);
/// The check `contract add` names when a provider does not have the deployed block.
const DEPLOYED_BLOCK: &str = "contract_deployed_block";
/// How far above the real deployed block the safety review's case put `--deployed-block`.
const FAR_ABOVE: u64 = 1_000_000;
/// Blocks a test mines after a deployment, so the newest block is above the deployed block.
const NEW_BLOCKS: u64 = 3;
/// anvil's finalized block is the head minus twice this, and its safe block lies between the two.
const SLOTS_IN_AN_EPOCH: u64 = 1;
/// Blocks a test mines after a transaction, so anvil's safe block is at or above its block.
const PAST_SAFE: u64 = 4 * SLOTS_IN_AN_EPOCH;
/// Longer than the engine waits for one provider call (`PROVIDER_CALL_TIMEOUT` of 2 s).
const BEYOND_CALL_TIMEOUT: Duration = Duration::from_secs(4);
/// The status and code of the API's refusal of an order while no checkout contract row is in use.
const NO_CONTRACT: u16 = 503;
const NO_CONTRACT_CODE: &str = "no_checkout_contract";

/// What a test adds to each version of the migration history, so the history names migrations
/// the binary does not have.
const UNKNOWN_VERSIONS: i64 = 1_000_000;

/// A deployment whose first contract is in use, and a second contract of the same key that is
/// not in the database yet.
async fn rotation() -> (Deployment, Contract) {
    let deployment = Deployment::new().await;
    deployment.add_row_in_use(&deployment.contract).await;
    let next = checkout::deploy_checkout(&deployment.anvil, deployment.key.address()).await;
    (deployment, next)
}

async fn add(deployment: &Deployment, contract: &Contract) -> bool {
    deployment.add_contract(contract).await
}

/// `contract add` of `contract` fails and names `check`.
async fn fails(deployment: &Deployment, contract: &Contract, check: &str) {
    let args = Deployment::add_args(contract);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    deployment.fails(&args, check).await;
}

/// `contract add` of `contract` fails, names `check`, and leaves the first row in use and the
/// new row out of use.
async fn refused(deployment: &Deployment, contract: &Contract, check: &str) {
    fails(deployment, contract, check).await;
    assert_eq!(
        deployment.rows().await,
        [
            (deployment.contract.address, true, false),
            (contract.address, false, false)
        ]
    );
}

/// `contract add` of `contract` leaves no row for it, fails, and names `check`.
async fn refused_without_a_row(deployment: &Deployment, contract: &Contract, check: &str) {
    let args = Deployment::add_args(contract);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (status, command) = run_to_end(&args, deployment.env()).await;
    deployment.markers.assert_absent(&command);
    assert_eq!(
        deployment.rows().await,
        [(deployment.contract.address, true, false)],
        "the contract add left a row:\n{}",
        command.lines().join("\n")
    );
    assert!(!status.success(), "{}", command.lines().join("\n"));
    let last = command.events().pop().expect("an event");
    assert_eq!(field(&last, "check"), check, "{last}");
}

/// `contract add` of `next` puts it into use and retires the first row.
async fn rotated(deployment: &Deployment, next: &Contract) {
    assert!(add(deployment, next).await, "contract add failed");
    assert_eq!(
        deployment.rows().await,
        [
            (deployment.contract.address, true, true),
            (next.address, true, false)
        ]
    );
}

#[tokio::test]
async fn a_contract_that_passes_goes_into_use_and_retires_the_row_before_it() {
    let (deployment, next) = rotation().await;
    rotated(&deployment, &next).await;
    // Adding the row in use again changes nothing.
    rotated(&deployment, &next).await;
    // The retired row never comes back.
    fails(&deployment, &deployment.contract, "checkout_contract").await;
}

#[tokio::test]
async fn a_retired_contract_stays_out_of_use() {
    let (deployment, next) = rotation().await;
    checkout::retire(&deployment.anvil, &next, &deployment.key).await;
    refused(&deployment, &next, "contract_retired").await;
}

#[tokio::test]
async fn a_contract_with_another_signer_leaves_no_row() {
    let (deployment, _) = rotation().await;
    let other = PrivateKeySigner::random().address();
    let deployed = checkout::deploy_checkout(&deployment.anvil, other).await;
    refused_without_a_row(
        &deployment,
        &Contract {
            signer: deployment.key.address(),
            ..deployed
        },
        "contract_signer",
    )
    .await;
}

#[tokio::test]
async fn a_mistyped_signer_leaves_no_row_and_the_right_one_puts_the_contract_into_use() {
    let (deployment, next) = rotation().await;
    let mistyped = PrivateKeySigner::random().address();
    refused_without_a_row(
        &deployment,
        &Contract {
            signer: mistyped,
            ..next
        },
        "contract_signer",
    )
    .await;
    rotated(&deployment, &next).await;
}

/// A contract that answers every read of the checks as this release's contract does, and whose
/// code holds one more function, leaves no row: the command builds the expected code hash from
/// this release's code, and never from the chain. This release's contract then goes into use.
#[tokio::test]
async fn a_contract_with_other_code_that_answers_every_probe_leaves_no_row() {
    let (deployment, next) = rotation().await;
    let impostor = checkout::deploy_impostor(&deployment.anvil, deployment.key.address()).await;
    for read in [
        ICheckout::SIGNERCall::SELECTOR,
        ICheckout::RECEIVER_CHECK_LIFETIMECall::SELECTOR,
        ICheckout::retiredCall::SELECTOR,
    ] {
        assert_eq!(
            deployment.anvil.call(impostor.address, &read).await,
            deployment.anvil.call(next.address, &read).await
        );
    }
    let order_id = honist_checkout::OrderId::from_uuid(uuid::Uuid::from_u128(PROBE_ORDER_ID));
    let terms = ICheckout::OrderTerms {
        orderId: order_id.to_bytes16(),
        token: USDC,
        amount: U256::from(1),
        receiver: Address::repeat_byte(2),
        deadline: 3,
    };
    let deployment_of = |contract: &Contract| CheckoutDeployment {
        chain_id: CHAIN,
        contract: contract.address,
        signer: contract.signer,
    };
    let probe = honist_checkout::OrderTerms {
        order_id,
        token: honist_checkout::TokenAddress::new(USDC).expect("token"),
        amount: honist_checkout::Amount::new(terms.amount).expect("amount"),
        receiver: honist_checkout::WalletAddress::new(terms.receiver).expect("receiver"),
        deadline: honist_checkout::Deadline::from_unix_seconds(terms.deadline),
    };
    assert_eq!(
        checkout::hash_order_terms(&deployment.anvil, impostor.address, terms).await,
        deployment_of(&impostor).terms_digest(&probe)
    );
    assert_ne!(impostor.code_hash, next.code_hash);
    refused_without_a_row(&deployment, &impostor, "contract_code_hash").await;
    rotated(&deployment, &next).await;
}

/// The engine's expected code hash of a deployment is the hash `expected-codehash.sh` prints and
/// `keccak256` of the code that anvil holds for it, for two signers.
#[tokio::test]
async fn the_expected_code_hash_is_the_scripts_and_the_deployed_codes() {
    let (deployment, _) = rotation().await;
    for signer in [
        deployment.key.address(),
        PrivateKeySigner::random().address(),
    ] {
        let contract = checkout::deploy_checkout(&deployment.anvil, signer).await;
        let expected = CheckoutDeployment {
            chain_id: CHAIN,
            contract: contract.address,
            signer,
        }
        .expected_code_hash()
        .expect("expected code hash");
        let output = std::process::Command::new(EXPECTED_CODEHASH_SCRIPT)
            .args([
                CHAIN.get().to_string(),
                contract.address.to_string(),
                signer.to_string(),
            ])
            .output()
            .expect("run expected-codehash.sh (Foundry, jq on PATH)");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let scripts: B256 = String::from_utf8(output.stdout)
            .expect("text")
            .trim()
            .parse()
            .expect("hash");
        assert_eq!(expected, scripts, "signer {signer}");
        assert_eq!(expected, contract.code_hash, "signer {signer}");
    }
}

#[tokio::test]
async fn a_contract_that_digests_the_probe_order_otherwise_stays_out_of_use() {
    let (deployment, next) = rotation().await;
    for proxy in [&deployment.primary, &deployment.secondary] {
        proxy.rewrite_call(ICheckout::hashOrderTermsCall::SELECTOR, |result| {
            *result = json!(B256::repeat_byte(0x0d));
        });
    }
    refused(&deployment, &next, "contract_terms_digest").await;
}

/// `honist_checkout::RECEIVER_CHECK_LIFETIME_SECONDS`, which the contract must hold.
const RECEIVER_CHECK_LIFETIME_SECONDS: u64 = 120;

/// A contract whose receiver check lifetime or digest of the probe receiver check differs from
/// the engine's, through both providers and through each one alone, stays out of use, and the
/// command names the check. With right answers, it goes into use.
#[tokio::test]
async fn a_contract_that_takes_another_receiver_check_stays_out_of_use() {
    let (deployment, next) = rotation().await;
    let wrong_lifetime = |result: &mut serde_json::Value| {
        *result = json!(format!("0x{:064x}", RECEIVER_CHECK_LIFETIME_SECONDS + 1));
    };
    let wrong_digest = |result: &mut serde_json::Value| {
        *result = json!(B256::repeat_byte(0x0d));
    };
    let proxies = [&deployment.primary, &deployment.secondary];
    for (read, wrong) in [
        (
            Read::ReceiverCheckLifetime,
            wrong_lifetime as fn(&mut serde_json::Value),
        ),
        (Read::ReceiverCheckDigest, wrong_digest),
    ] {
        for wrong_ones in [&proxies[..], &proxies[..1], &proxies[1..]] {
            eprintln!("{} provider(s) answer {read:?} wrong", wrong_ones.len());
            for proxy in wrong_ones {
                proxy.rewrite_read(read, wrong);
            }
            refused(&deployment, &next, read.check()).await;
            for proxy in proxies {
                proxy.set(Behavior::Pass);
            }
        }
    }
    rotated(&deployment, &next).await;
}

#[tokio::test]
async fn a_signer_that_is_not_the_engine_key_stays_out_of_use() {
    let (deployment, _) = rotation().await;
    let other = PrivateKeySigner::random().address();
    let deployed = checkout::deploy_checkout(&deployment.anvil, other).await;
    refused(&deployment, &deployed, "signing_key").await;
}

/// A row stored for the address with another signer, deployed block, or code hash than the
/// command's, as only the database's owner could have written it, refuses the command and stays
/// out of use.
#[tokio::test]
async fn a_stored_row_with_another_field_is_refused_for_each_field() {
    let (deployment, _) = rotation().await;
    let mut rows = vec![(deployment.contract.address, true, false)];
    for field_name in ["signer", "deployed block", "code hash"] {
        eprintln!("the stored row has another {field_name}");
        let next = checkout::deploy_checkout(&deployment.anvil, deployment.key.address()).await;
        let mut code_hash = next.code_hash;
        code_hash.0[0] ^= 1;
        let stored = match field_name {
            "signer" => Contract {
                signer: PrivateKeySigner::random().address(),
                ..next
            },
            "deployed block" => Contract {
                deployed: next.deployed + 1,
                ..next
            },
            _ => Contract { code_hash, ..next },
        };
        deployment.add_row(&stored).await;
        rows.push((next.address, false, false));
        fails(&deployment, &next, "checkout_contract").await;
        assert_eq!(deployment.rows().await, rows, "{field_name}");
    }
}

#[tokio::test]
async fn a_failed_add_for_a_provider_fault_can_be_run_again() {
    let (deployment, next) = rotation().await;
    // `retired()` is read after the insert.
    deployment.secondary.fail(Read::Retired, Fault::Drop);
    refused(&deployment, &next, "contract_retired").await;
    deployment.secondary.set(Behavior::Pass);
    rotated(&deployment, &next).await;
}

/// A signer or a code that one provider confirms and the other does not leaves no row.
#[tokio::test]
async fn one_provider_confirms_and_the_other_does_not() {
    let (deployment, next) = rotation().await;
    for (name, proxy) in deployment.proxies() {
        for (read, wrong) in [
            (
                Read::Signer,
                (|result: &mut serde_json::Value| {
                    *result = json!(B256::left_padding_from(&[1]));
                }) as fn(&mut serde_json::Value),
            ),
            (Read::Code, |result: &mut serde_json::Value| {
                let mut code = result.as_str().expect("hex").to_owned();
                let last = code.pop().expect("a digit");
                code.push(if last == '0' { '1' } else { '0' });
                *result = json!(code);
            }),
        ] {
            eprintln!("the {name} provider answers {read:?} wrong");
            proxy.rewrite_read(read, wrong);
            refused_without_a_row(&deployment, &next, read.check()).await;
            proxy.set(Behavior::Pass);
        }
    }
    rotated(&deployment, &next).await;
}

/// On a database that holds no block yet, a deployed block one above the newest block leaves no
/// row, and the newest block itself puts the contract into use.
#[tokio::test]
async fn a_deployed_block_above_the_newest_block_leaves_no_row_on_a_fresh_database() {
    let (deployment, next) = rotation().await;
    deployment.anvil.mine(NEW_BLOCKS).await;
    let head = deployment.anvil.head().await;
    assert_eq!(deployment.stored_tip().await, None);
    let above = Contract {
        deployed: head + 1,
        ..next
    };
    refused_without_a_row(&deployment, &above, DEPLOYED_BLOCK).await;
    let newest = Contract {
        deployed: head,
        ..next
    };
    rotated(&deployment, &newest).await;
}

/// The safety review's case: after the reader stored blocks, the real deployed block plus
/// `FAR_ABOVE` leaves no row, and the real deployed block puts the contract into use.
#[tokio::test]
async fn a_deployed_block_far_above_the_real_one_leaves_no_row_after_blocks_are_stored() {
    let (deployment, next) = rotation().await;
    let (engine, _) = deployment.start().await;
    deployment.wait_stored_head().await;
    deployment.stop(engine).await;
    let far = Contract {
        deployed: next.deployed + FAR_ABOVE,
        ..next
    };
    refused_without_a_row(&deployment, &far, DEPLOYED_BLOCK).await;
    rotated(&deployment, &next).await;
}

/// Each provider in turn gives no answer, an error, or an answer that is not a block number to
/// the newest block read, while the other answers: the command leaves no row.
#[tokio::test]
async fn a_provider_that_fails_the_newest_block_read_leaves_no_row() {
    let (deployment, next) = rotation().await;
    for (name, proxy) in deployment.proxies() {
        for fault in [
            Fault::Drop,
            Fault::Status(StatusCode::INTERNAL_SERVER_ERROR),
            Fault::ErrorAnswer,
            Fault::Delay(BEYOND_CALL_TIMEOUT),
        ] {
            eprintln!("the {name} provider gives {fault:?} to the newest block read");
            proxy.fail(Read::BlockNumber, fault);
            refused_without_a_row(&deployment, &next, DEPLOYED_BLOCK).await;
        }
        eprintln!("the {name} provider answers the newest block read with no number");
        proxy.rewrite_read(Read::BlockNumber, |result| *result = json!("not a number"));
        refused_without_a_row(&deployment, &next, DEPLOYED_BLOCK).await;
        proxy.set(Behavior::Pass);
    }
    rotated(&deployment, &next).await;
}

/// Each provider in turn reads a newest block one below the deployed block, while the other reads
/// the deployed block: the command leaves no row.
#[tokio::test]
async fn a_provider_whose_newest_block_is_below_the_deployed_block_leaves_no_row() {
    let (deployment, next) = rotation().await;
    assert_eq!(deployment.anvil.head().await, next.deployed);
    let behind = next.deployed - 1;
    for (name, proxy) in deployment.proxies() {
        eprintln!("the {name} provider reads block {behind} as its newest");
        proxy.rewrite_read(Read::BlockNumber, move |result| {
            *result = json!(format!("{behind:#x}"));
        });
        refused_without_a_row(&deployment, &next, DEPLOYED_BLOCK).await;
        proxy.set(Behavior::Pass);
    }
    rotated(&deployment, &next).await;
}

/// The safety review's control case: a contract added with its real deployed block goes into use,
/// and when the chain retires it, the engine reads the retire at a safe block, marks the row
/// retired, raises its alert, and signs no new order.
#[tokio::test]
async fn a_contract_added_with_its_deployed_block_is_retired_when_the_chain_retires_it() {
    let mut deployment = Deployment::with_epoch(SLOTS_IN_AN_EPOCH).await;
    deployment.add_row_in_use(&deployment.contract).await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let next = checkout::deploy_checkout(&deployment.anvil, deployment.key.address()).await;
    deployment.anvil.mine(PAST_SAFE).await;
    rotated(&deployment, &next).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order(&address, &app, "before-the-retire").await;
    assert_eq!(status, SIGNED, "{order}");
    assert_eq!(
        order["checkout_contract"]["address"],
        next.address.to_checksum(None)
    );

    checkout::retire(&deployment.anvil, &next, &deployment.key).await;
    deployment.anvil.mine(PAST_SAFE).await;
    engine
        .wait_alert(SOON, "checkout_contract_retired_on_chain")
        .await;
    assert_eq!(
        deployment.rows().await,
        [
            (deployment.contract.address, true, true),
            (next.address, true, true)
        ]
    );
    let (status, refusal) = post_order(&address, &app, "after-the-retire").await;
    assert_eq!(status, NO_CONTRACT, "{refusal}");
    assert_eq!(refusal["code"], NO_CONTRACT_CODE, "{refusal}");
    deployment.stop(engine).await;
}

#[tokio::test]
async fn providers_of_another_chain_leave_no_row() {
    let (deployment, next) = rotation().await;
    for (_, proxy) in deployment.proxies() {
        proxy.rewrite_read(Read::ChainId, |result| *result = json!(BASE));
    }
    refused_without_a_row(&deployment, &next, "chain_id").await;
}

/// Starts `contract add` of `next` and ends it with SIGKILL while both providers hold its first
/// `held` read.
async fn killed_during(deployment: &Deployment, next: &Contract, held: Read) {
    let reached = Arc::new(AtomicBool::new(false));
    for (_, proxy) in deployment.proxies() {
        let reached = Arc::clone(&reached);
        proxy.set(Behavior::Faulty(Arc::new(move |method, params| {
            held.is(method, params).then(|| {
                reached.store(true, Ordering::SeqCst);
                Fault::Delay(HELD_READ)
            })
        })));
    }
    let args = Deployment::add_args(next);
    let mut command = deployment.spawn(&args.iter().map(String::as_str).collect::<Vec<_>>());
    let deadline = Instant::now() + SOON;
    while !reached.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "contract add made no {held:?} read within {SOON:?}"
        );
        tokio::time::sleep(READ_POLL).await;
    }
    command.signal("KILL");
    command.exit(COMMAND_LIMIT).await;
    deployment.markers.assert_absent(&command);
    for (_, proxy) in deployment.proxies() {
        proxy.set(Behavior::Pass);
    }
}

/// Killed at its code read, before its insert, the command leaves no row, and runs again.
#[tokio::test]
async fn a_contract_add_killed_before_its_insert_leaves_no_row() {
    let (deployment, next) = rotation().await;
    killed_during(&deployment, &next, Read::Code).await;
    assert_eq!(
        deployment.rows().await,
        [(deployment.contract.address, true, false)]
    );
    rotated(&deployment, &next).await;
}

/// Killed at its `retired()` read, after its insert, the command leaves the new row out of use:
/// the engine signs for the row in use before it, and the command runs again.
#[tokio::test]
async fn a_contract_add_killed_after_its_insert_leaves_the_new_row_out_of_use() {
    let (mut deployment, next) = rotation().await;
    killed_during(&deployment, &next, Read::Retired).await;
    assert_eq!(
        deployment.rows().await,
        [
            (deployment.contract.address, true, false),
            (next.address, false, false)
        ]
    );
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order(&address, &app, "order-1").await;
    assert_eq!(status, SIGNED, "{order}");
    assert_eq!(
        order["checkout_contract"]["address"],
        deployment.contract.address.to_checksum(None)
    );
    deployment.stop(engine).await;
    rotated(&deployment, &next).await;
}

/// The database refuses to put the new row into use, after the command retired the row in use
/// before it in the same transaction: the row in use stays in use.
#[tokio::test]
async fn a_failure_after_the_old_row_is_retired_leaves_the_old_row_in_use() {
    let (deployment, next) = rotation().await;
    deployment
        .db
        .execute(
            "CREATE FUNCTION refuse_check() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'this test refuses to put a row into use'; END $$; \
             CREATE TRIGGER refuse_check BEFORE UPDATE ON checkout_contracts FOR EACH ROW \
             WHEN (OLD.verified_at IS NULL AND NEW.verified_at IS NOT NULL) \
             EXECUTE FUNCTION refuse_check()",
        )
        .await;
    refused(&deployment, &next, "checkout_contract").await;
}

/// Two commands at once, both of whose `hashOrderTerms(probe)` reads each provider holds so both
/// have read the rows before either commits: of two addresses, and of one address twice.
#[tokio::test]
async fn two_adds_at_once_leave_one_row_in_use() {
    let (deployment, _) = rotation().await;
    for (_, proxy) in deployment.proxies() {
        proxy.set(Behavior::Faulty(Arc::new(|method, params| {
            Read::Digest
                .is(method, params)
                .then_some(Fault::Delay(HELD_DIGEST_READ))
        })));
    }
    for round in 0..2 * CONCURRENT_ROUNDS {
        let first = checkout::deploy_checkout(&deployment.anvil, deployment.key.address()).await;
        let second = if round < CONCURRENT_ROUNDS {
            checkout::deploy_checkout(&deployment.anvil, deployment.key.address()).await
        } else {
            first
        };
        let mut commands = [first, second].map(|contract| {
            let args = Deployment::add_args(&contract);
            deployment.spawn(&args.iter().map(String::as_str).collect::<Vec<_>>())
        });
        let mut succeeded = 0;
        for command in &mut commands {
            let status = command.exit(COMMAND_LIMIT).await;
            deployment.markers.assert_absent(command);
            if status.success() {
                succeeded += 1;
            } else {
                // The database refuses a second row in use at the commit of the later command.
                // The notice of the rollback that sqlx sends after the failed commit can come
                // after the refusal, so the refusal is the last event that names a check.
                let events = command.events();
                let refusal = events
                    .iter()
                    .rev()
                    .find(|event| !field(event, "check").is_empty())
                    .expect("a refusal");
                assert_eq!(
                    field(refusal, "check"),
                    "checkout_contract",
                    "round {round}: {refusal}"
                );
            }
        }
        let rows = deployment.rows().await;
        let in_use = rows
            .iter()
            .filter(|(_, verified, retired)| *verified && !*retired)
            .count();
        assert_eq!(in_use, 1, "round {round}: {rows:?}");
        assert!(succeeded >= 1, "round {round}: {rows:?}");
    }
}

/// The engine starts with no row in use, as after a retire in the database; a row that `contract
/// add` puts into use while the engine runs gets no order until the engine starts again.
#[tokio::test]
async fn a_row_put_into_use_while_the_engine_runs_gets_orders_after_the_next_start() {
    let (mut deployment, next) = rotation().await;
    deployment
        .db
        .execute("UPDATE checkout_contracts SET retired_at = now()")
        .await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order(&address, &app, "order-1").await;
    assert_ne!(status, SIGNED, "no row is in use: {order}");

    assert!(add(&deployment, &next).await);
    assert_eq!(
        deployment.rows().await,
        [
            (deployment.contract.address, true, true),
            (next.address, true, false)
        ]
    );
    let (status, order) = post_order(&address, &app, "order-2").await;
    assert_ne!(
        status, SIGNED,
        "a row put into use while the engine runs: {order}"
    );
    deployment.stop(engine).await;

    let (engine, address) = deployment.start().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order(&address, &app, "order-3").await;
    assert_eq!(status, SIGNED, "{order}");
    assert_eq!(
        order["checkout_contract"]["address"],
        next.address.to_checksum(None)
    );
    deployment.stop(engine).await;
}

/// `contract add` commits between the engine's read of the row in use and its last check of that
/// row on chain: the engine signs for neither row.
#[tokio::test]
async fn a_start_that_races_contract_add_signs_for_no_row() {
    let (mut deployment, next) = rotation().await;
    let hook = Hook::start().await;
    let app = deployment.add_app(&hook.url).await;
    let read = Arc::new(AtomicBool::new(false));
    for (_, proxy) in deployment.proxies() {
        let read = Arc::clone(&read);
        proxy.set(Behavior::Faulty(Arc::new(move |method, params| {
            [
                Read::Retired,
                Read::Signer,
                Read::Digest,
                Read::ReceiverCheckLifetime,
                Read::ReceiverCheckDigest,
                Read::Code,
            ]
            .iter()
            .any(|check| check.is(method, params))
            .then(|| {
                read.store(true, Ordering::SeqCst);
                Fault::Delay(SLOW_READ)
            })
        })));
    }
    // `contract add` reads the chain through proxies of its own, which hold nothing.
    let fast = [
        Proxy::start(deployment.anvil.url.clone()).await,
        Proxy::start(deployment.anvil.url.clone()).await,
    ];
    let mut env = deployment.env().to_vec();
    for (variable, proxy) in ["RPC_URL_PRIMARY", "RPC_URL_SECONDARY"].iter().zip(&fast) {
        let url = provider_url(&mut deployment.markers, proxy.port);
        for (name, value) in &mut env {
            if name == variable {
                value.clone_from(&url);
            }
        }
    }

    let engine = deployment.spawn(&["run"]);
    let deadline = Instant::now() + SOON;
    while !read.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "the engine made no check read within {SOON:?}"
        );
        tokio::time::sleep(READ_POLL).await;
    }
    let args = Deployment::add_args(&next);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (status, add) = run_to_end(&args, &env).await;
    deployment.markers.assert_absent(&add);
    assert!(status.success(), "{}", add.lines().join("\n"));
    assert_eq!(
        deployment.rows().await,
        [
            (deployment.contract.address, true, true),
            (next.address, true, false)
        ]
    );

    let address = engine.address().await;
    deployment.wait_stored_head().await;
    let (status, order) = post_order(&address, &app, "order-1").await;
    assert_ne!(
        status, SIGNED,
        "signed for a row this process never checked: {order}"
    );
    deployment.stop(engine).await;
}

/// `contract add` runs the role check and the schema check of `honist run` on its own connection
/// before it reads or writes a row: the HTTP role's URL or the owner role's URL in place of the
/// worker role's, a worker role that can create a function, and a schema behind the binary each
/// leave no row. With each put right, the same command puts the contract into use.
#[tokio::test]
async fn contract_add_checks_its_database_role_and_the_schema_before_any_row() {
    let (mut deployment, next) = rotation().await;
    let worker = deployment.setting("DATABASE_URL_WORKER").to_owned();
    for other in ["DATABASE_URL_HTTP", "DATABASE_URL_OWNER"] {
        eprintln!("the URL of {other} in place of the worker role's");
        let url = deployment.setting(other).to_owned();
        deployment.set("DATABASE_URL_WORKER", &url);
        refused_without_a_row(&deployment, &next, "database_roles").await;
    }
    deployment.set("DATABASE_URL_WORKER", &worker);

    eprintln!("a worker role that can create a function");
    deployment.db.execute("CREATE SCHEMA scratch").await;
    deployment
        .db
        .execute("GRANT CREATE ON SCHEMA scratch TO honist_worker")
        .await;
    refused_without_a_row(&deployment, &next, "database_roles").await;
    deployment.db.execute("DROP SCHEMA scratch").await;

    eprintln!("a schema behind the binary");
    let history = deployment
        .db
        .change_roles(
            &format!("UPDATE _sqlx_migrations SET version = version + {UNKNOWN_VERSIONS}"),
            &format!("UPDATE _sqlx_migrations SET version = version - {UNKNOWN_VERSIONS}"),
        )
        .await;
    refused_without_a_row(&deployment, &next, "schema").await;
    drop(history);
    rotated(&deployment, &next).await;
}
