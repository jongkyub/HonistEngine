//! The wallet proof against a real chain: anvil on `CHAIN` behind two proxies, one per node
//! provider, with the test wallets of `tests/contracts`. A key signs as a wallet's key does, over
//! the EIP-191 hash of the message's text.

use std::time::{Duration, Instant};

use alloy_primitives::{Address, B256, hex};
use alloy_signer_local::PrivateKeySigner;
use honist_api::PublicOrigin;
use honist_api::wallet_proof::{
    ERC6492_SUFFIX, MIN_NONCE_LEN, Nonce, PROVIDER_CALL_TIMEOUT, Proof, ProofError, ProviderName,
    Providers, SameOrigin, SignInMessage, SignInTime, Statement, VALIDATOR_INIT_CODE, prove,
};
use serde_json::json;
use tracing::Level;

use crate::anvil::Anvil;
use crate::chain::{
    Chain, OddMode, SLOTS_IN_AN_EPOCH, deploy_odd_wallet, forge_build, set_answer_call,
    set_odd_mode, sign, wrap_erc6492,
};
use crate::proxy::{Behavior, Proxy};
use crate::support::{CHAIN, OTHER_CHAIN, ThreadLogs, no_providers, unique_address, unique_hash};

/// 2026-12-10T00:00:00Z.
const ISSUED_AT: i64 = 1_796_860_800;
/// The default page lifetime, 15 minutes.
const LIFETIME_SECONDS: i64 = 15 * 60;
const NONCE: &str = "0123456789abcdef0123456789abcdef";
const ORIGIN: &str = "https://pay.example";
const PAGE: &str = "https://pay.example/v1/payout-page";
const STATEMENT: &str = "Make this wallet the payout wallet of the app in the test.";
/// EIP-1271's magic value, as the 32-byte word the ABI returns it in.
const MAGIC_WORD: [u8; 32] = {
    let mut word = [0u8; 32];
    word[0] = 0x16;
    word[1] = 0x26;
    word[2] = 0xba;
    word[3] = 0x7e;
    word
};
/// Longer than `PROVIDER_CALL_TIMEOUT`, so a provider this slow gives no answer in time.
const SLOW: Duration = Duration::from_secs(6);
const ERC6492_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/erc6492");
const VALIDATOR_ARTIFACT: &str = "ValidateSigOffchain.sol/ValidateSigOffchain.json";
/// How long each provider holds a call in the test that both are asked at once: shorter than
/// `PROVIDER_CALL_TIMEOUT`, so each still answers in time.
const HELD_CALL: Duration = Duration::from_secs(1);
/// The byte of a 65-byte key signature that names its y parity, 27 or 28 as `personal_sign` and
/// the test's own signing write it.
const PARITY_BYTE: usize = 64;
const EVEN_PARITY: u8 = 27;
const ODD_PARITY: u8 = 28;
/// The precompiles up to Prague sit at 0x01 to 0x11, and Osaka's P256VERIFY at 0x100. None holds
/// code a wallet runs.
const LAST_PRAGUE_PRECOMPILE: u8 = 0x11;
const P256VERIFY: u16 = 0x100;
/// A signature longer than a key's and shorter than any ERC-6492 wrapper.
const LONG_SIGNATURE_BYTES: usize = 300;
/// What a wallet contract may return, as long as the largest body the proof route reads.
const LONG_ANSWER_BYTES: usize = 64 * 1024;
/// A bound on the warning of two answers that disagree. Each answer shows as its length and its
/// first 256 bytes in hex, about 530 characters, and the line's time, level, target, and message
/// add about 200: some 1,260 in all. Two whole answers of `LONG_ANSWER_BYTES` take 256 KiB of hex.
const LONGEST_DISAGREEMENT_LINE: usize = 2 * 1024;
const DISAGREEMENT: &str = "the node providers gave two answers to one wallet proof call";
/// A provider's endpoint, as a deployment's settings could name it.
const ENDPOINT: &str = "https://node.example/v1/key-0123?apikey=one";

/// A change to one proxy that makes its provider give no answer.
pub type ProviderFailure = fn(&Proxy);

/// Every way the tests make a provider give no answer: a dropped connection, an answer slower
/// than `PROVIDER_CALL_TIMEOUT`, an HTTP error, a JSON-RPC error answer, and a provider on
/// another chain.
pub fn provider_failures() -> [(&'static str, ProviderFailure); 5] {
    [
        ("drop", |proxy| proxy.set(Behavior::Drop)),
        ("slow", |proxy| proxy.set(Behavior::Delay(SLOW))),
        ("http error", |proxy| proxy.set(Behavior::Refuse(503))),
        ("error answer", |proxy| {
            proxy.rewrite_answers(|method, _, answer| {
                if method == "eth_call" {
                    *answer = json!({
                        "jsonrpc": "2.0",
                        "id": answer["id"].clone(),
                        "error": {"code": -32005, "message": "request limit reached"},
                    });
                }
            });
        }),
        ("other chain", |proxy| {
            proxy.rewrite(|method, _, result| {
                if method == "eth_chainId" {
                    *result = json!(format!("{:#x}", OTHER_CHAIN.get()));
                }
            });
        }),
    ]
}

/// A message of a fixed page for the wallet at `address`.
pub fn message(address: Address) -> SignInMessage {
    SignInMessage {
        origin: PublicOrigin::parse(ORIGIN).expect("origin"),
        address,
        statement: Statement::new(STATEMENT.to_owned()).expect("statement"),
        uri: PAGE.to_owned(),
        chain_id: CHAIN.get(),
        nonce: Nonce::new(NONCE.to_owned()).expect("nonce"),
        issued_at: SignInTime::from_unix_seconds(ISSUED_AT).expect("time"),
        expires_at: SignInTime::from_unix_seconds(ISSUED_AT + LIFETIME_SECONDS).expect("time"),
    }
}

/// Each copy of `original` with one field changed.
fn one_field_changed(original: &SignInMessage) -> Vec<(&'static str, SignInMessage)> {
    let changed = |change: &dyn Fn(&mut SignInMessage)| {
        let mut message = original.clone();
        change(&mut message);
        message
    };
    vec![
        ("address", changed(&|m| m.address = unique_address())),
        (
            "statement",
            changed(&|m| {
                m.statement = Statement::new("Make this wallet the payout wallet.".to_owned())
                    .expect("statement");
            }),
        ),
        ("chain id", changed(&|m| m.chain_id = OTHER_CHAIN.get())),
        (
            "nonce",
            changed(&|m| m.nonce = Nonce::new("fedcba9876543210".to_owned()).expect("nonce")),
        ),
        (
            "origin",
            changed(&|m| {
                m.origin = PublicOrigin::parse("https://pay.example:8443").expect("origin")
            }),
        ),
        (
            "uri",
            changed(&|m| m.uri = "https://pay.example/v1/other-page".to_owned()),
        ),
        (
            "issue time",
            changed(&|m| {
                m.issued_at = SignInTime::from_unix_seconds(ISSUED_AT + 1).expect("time");
            }),
        ),
        (
            "expiry time",
            changed(&|m| {
                m.expires_at =
                    SignInTime::from_unix_seconds(ISSUED_AT + LIFETIME_SECONDS + 1).expect("time");
            }),
        ),
    ]
}

/// The message is EIP-4361's, line by line, with the address in EIP-55 mixed case and both times
/// in RFC 3339.
#[test]
fn the_message_is_eip_4361_text() {
    let address: Address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
        .parse()
        .expect("address");
    assert_eq!(
        message(address).text(),
        "https://pay.example wants you to sign in with your Ethereum account:\n\
         0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266\n\
         \n\
         Make this wallet the payout wallet of the app in the test.\n\
         \n\
         URI: https://pay.example/v1/payout-page\n\
         Version: 1\n\
         Chain ID: 31337\n\
         Nonce: 0123456789abcdef0123456789abcdef\n\
         Issued At: 2026-12-10T00:00:00Z\n\
         Expiration Time: 2026-12-10T00:15:00Z"
    );
}

/// A statement holds only what EIP-4361 allows, on one line with no carriage return, a semicolon
/// among RFC 3986's reserved characters, and a nonce is at least 8 letters and digits.
#[test]
fn a_statement_and_a_nonce_hold_only_what_eip_4361_allows() {
    for refused in [
        "two\nlines",
        "one\rline",
        "a \"quote\"",
        "<tag>",
        "caf\u{e9}",
        "back\\slash",
        "100%",
    ] {
        assert_eq!(Statement::new(refused.to_owned()), None, "{refused:?}");
    }
    assert!(Statement::new("Pay: this wallet; at 100 (ok)?".to_owned()).is_some());
    let shortest = "a".repeat(MIN_NONCE_LEN);
    assert!(Nonce::new(shortest.clone()).is_some());
    assert_eq!(Nonce::new(shortest[1..].to_owned()), None);
    assert_eq!(Nonce::new("0123-4567-89".to_owned()), None);
}

/// A key's signature proves its own address with no chain read: the providers here answer
/// nothing.
#[tokio::test]
async fn a_key_proves_its_own_address() {
    let key = PrivateKeySigner::random();
    let message = message(key.address());
    let signature = sign(&key, &message.text());
    assert_eq!(
        prove(&no_providers(), &message, &signature).await,
        Ok(Proof::Key)
    );
}

#[tokio::test]
async fn a_deployed_wallet_contract_proves_itself() {
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let message = message(wallet);
    let signature = sign(&owner, &message.text());
    assert_eq!(
        prove(&chain.providers(), &message, &signature).await,
        Ok(Proof::Contract)
    );
}

/// An ERC-6492 signature proves a wallet that is not deployed, and the proof deploys nothing.
#[tokio::test]
async fn an_undeployed_wallet_proves_itself_by_erc_6492() {
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let (wallet, deploy) = chain
        .undeployed_wallet(owner.address(), unique_hash())
        .await;
    assert!(chain.code(wallet).await.is_empty());
    let message = message(wallet);
    let signature = chain.wrap_erc6492(deploy, &sign(&owner, &message.text()));
    assert_eq!(
        prove(&chain.providers(), &message, &signature).await,
        Ok(Proof::Undeployed)
    );
    assert!(chain.code(wallet).await.is_empty());
}

/// Another key's signature proves nothing, for a key's address, a wallet contract, and an
/// undeployed wallet.
#[tokio::test]
async fn a_signature_by_another_key_proves_nothing() {
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let stranger = PrivateKeySigner::random();

    let key_message = message(owner.address());
    let signature = sign(&stranger, &key_message.text());
    assert_eq!(
        prove(&chain.providers(), &key_message, &signature).await,
        Err(ProofError::NotProven)
    );

    let wallet = chain.deploy_wallet(owner.address()).await;
    let wallet_message = message(wallet);
    let signature = sign(&stranger, &wallet_message.text());
    assert_eq!(
        prove(&chain.providers(), &wallet_message, &signature).await,
        Err(ProofError::NotProven)
    );

    let (undeployed, deploy) = chain
        .undeployed_wallet(owner.address(), unique_hash())
        .await;
    let undeployed_message = message(undeployed);
    let signature = chain.wrap_erc6492(deploy, &sign(&stranger, &undeployed_message.text()));
    assert_eq!(
        prove(&chain.providers(), &undeployed_message, &signature).await,
        Err(ProofError::NotProven)
    );
}

/// A signature of a message that differs from the engine's in one field proves nothing: for a
/// key, a wallet contract, and an undeployed wallet.
#[tokio::test]
async fn a_message_that_differs_in_one_field_proves_nothing() {
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let (undeployed, deploy) = chain
        .undeployed_wallet(owner.address(), unique_hash())
        .await;
    for (kind, address) in [
        ("key", owner.address()),
        ("wallet", wallet),
        ("undeployed", undeployed),
    ] {
        let original = message(address);
        for (field, changed) in one_field_changed(&original) {
            let mut signature = sign(&owner, &changed.text());
            if address == undeployed {
                signature = chain.wrap_erc6492(deploy.clone(), &signature);
            }
            assert_eq!(
                prove(&chain.providers(), &original, &signature).await,
                Err(ProofError::NotProven),
                "{kind}: {field}"
            );
        }
    }
}

/// A signature of the same message for another chain id proves nothing on the engine's chain.
#[tokio::test]
async fn a_signature_for_another_chain_proves_nothing() {
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    for address in [owner.address(), wallet] {
        let engine = message(address);
        let mut other_chain = engine.clone();
        other_chain.chain_id = OTHER_CHAIN.get();
        let signature = sign(&owner, &other_chain.text());
        if address == owner.address() {
            assert_eq!(
                prove(&chain.providers(), &other_chain, &signature).await,
                Ok(Proof::Key)
            );
        }
        assert_eq!(
            prove(&chain.providers(), &engine, &signature).await,
            Err(ProofError::NotProven)
        );
    }
}

/// A wallet contract proves itself only with EIP-1271's magic value in the exact word the ABI
/// returns it in: any other answer, and a revert, prove nothing.
#[tokio::test]
async fn a_wallet_contract_proves_itself_only_with_the_magic_value() {
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let message = message(wallet);
    let signature = sign(&owner, &message.text());
    let mut nonzero_padding = MAGIC_WORD;
    nonzero_padding[31] = 1;
    let one = B256::with_last_byte(1);
    let mut magic_last = [0u8; 32];
    magic_last[28..].copy_from_slice(&MAGIC_WORD[..4]);
    let answers: [(&str, Vec<u8>); 10] = [
        ("nothing", Vec::new()),
        ("zero", B256::ZERO.to_vec()),
        ("one", one.to_vec()),
        (
            "refused",
            [0xff; 4].iter().copied().chain([0; 28]).collect(),
        ),
        ("magic without padding", MAGIC_WORD[..4].to_vec()),
        ("magic in 31 bytes", MAGIC_WORD[..31].to_vec()),
        ("magic with nonzero padding", nonzero_padding.to_vec()),
        ("magic in the last four bytes", magic_last.to_vec()),
        (
            "magic and one byte more",
            MAGIC_WORD.iter().copied().chain([0]).collect(),
        ),
        (
            "magic and a zero word",
            MAGIC_WORD.iter().copied().chain([0; 32]).collect(),
        ),
    ];
    for (what, answer) in answers {
        chain.set_answer(wallet, &answer).await;
        assert_eq!(
            prove(&chain.providers(), &message, &signature).await,
            Err(ProofError::NotProven),
            "{what}"
        );
    }
    chain.set_answer(wallet, &MAGIC_WORD).await;
    assert_eq!(
        prove(&chain.providers(), &message, &signature).await,
        Ok(Proof::Contract)
    );
    chain.set_revert(wallet).await;
    assert_eq!(
        prove(&chain.providers(), &message, &signature).await,
        Err(ProofError::NotProven)
    );
}

/// One provider's valid answer proves nothing while the other's is not valid, whichever provider
/// gives it: for a wallet contract and for an undeployed wallet.
#[tokio::test]
async fn one_provider_alone_proves_nothing() {
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let stranger = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let (undeployed, deploy) = chain
        .undeployed_wallet(owner.address(), unique_hash())
        .await;
    let wallet_message = message(wallet);
    let undeployed_message = message(undeployed);
    // A stranger's signatures: the chain finds each not valid.
    let wallet_signature = sign(&stranger, &wallet_message.text());
    let undeployed_signature =
        chain.wrap_erc6492(deploy, &sign(&stranger, &undeployed_message.text()));
    let cases = [
        (
            &wallet_message,
            &wallet_signature,
            format!("{:#x}", B256::from(MAGIC_WORD)),
        ),
        (
            &undeployed_message,
            &undeployed_signature,
            "0x01".to_owned(),
        ),
    ];
    for (message, signature, valid) in cases {
        for (liar, honest) in [
            (&chain.primary, &chain.secondary),
            (&chain.secondary, &chain.primary),
        ] {
            let valid = valid.clone();
            liar.rewrite(move |method, _, result| {
                if method == "eth_call" {
                    *result = json!(valid);
                }
            });
            assert_eq!(
                prove(&chain.providers(), message, signature).await,
                Err(ProofError::ProvidersDisagree)
            );
            liar.pass();
            honest.pass();
        }
    }
}

/// A provider that gives no answer refuses the proof, never passes it: a dropped connection, an
/// answer slower than `PROVIDER_CALL_TIMEOUT`, an HTTP error, an error answer, and a provider on
/// another chain.
#[tokio::test]
async fn a_provider_without_an_answer_refuses_the_proof() {
    assert!(SLOW > PROVIDER_CALL_TIMEOUT);
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let (undeployed, deploy) = chain
        .undeployed_wallet(owner.address(), unique_hash())
        .await;
    let wallet_message = message(wallet);
    let undeployed_message = message(undeployed);
    let wallet_signature = sign(&owner, &wallet_message.text());
    let undeployed_signature =
        chain.wrap_erc6492(deploy, &sign(&owner, &undeployed_message.text()));
    for (message, signature) in [
        (&wallet_message, &wallet_signature),
        (&undeployed_message, &undeployed_signature),
    ] {
        assert!(prove(&chain.providers(), message, signature).await.is_ok());
        for (what, fail) in provider_failures() {
            for (proxy, name) in [
                (&chain.primary, ProviderName::Primary),
                (&chain.secondary, ProviderName::Secondary),
            ] {
                fail(proxy);
                assert_eq!(
                    prove(&chain.providers(), message, signature).await,
                    Err(ProofError::ProviderUnavailable(name)),
                    "{what} {name}"
                );
                proxy.pass();
            }
        }
    }
}

/// A wallet contract is asked with no caller, as an `eth_call` without `from` is: one that answers
/// the magic word to the zero address only proves itself, and one that answers it to contracts
/// only proves nothing. A wallet that echoes the call proves nothing, and one whose call burns all
/// gas or hits the invalid opcode gets no answer from a provider, so it proves nothing either.
#[tokio::test]
async fn a_wallet_contract_is_asked_with_no_caller_and_a_failed_call_proves_nothing() {
    let chain = Chain::start().await;
    let wallet = deploy_odd_wallet(&chain.anvil).await;
    let message = message(wallet);
    let signature = sign(&PrivateKeySigner::random(), &message.text());
    for (mode, expected) in [
        (OddMode::Magic, Ok(Proof::Contract)),
        (OddMode::MagicToZeroCaller, Ok(Proof::Contract)),
        (OddMode::MagicToContractCaller, Err(ProofError::NotProven)),
        (OddMode::Echo, Err(ProofError::NotProven)),
        (
            OddMode::BurnGas,
            Err(ProofError::ProviderUnavailable(ProviderName::Primary)),
        ),
        (
            OddMode::Invalid,
            Err(ProofError::ProviderUnavailable(ProviderName::Primary)),
        ),
    ] {
        set_odd_mode(&chain.anvil, wallet, mode).await;
        assert_eq!(
            prove(&chain.providers(), &message, &signature).await,
            expected,
            "{mode:?}"
        );
    }
}

/// Two real nodes at two heights give two answers for a wallet whose answer depends on the block:
/// the proof is refused while they are apart, and not once they are level again.
#[tokio::test]
async fn two_nodes_at_two_heights_disagree() {
    let first = Anvil::start(CHAIN.get(), SLOTS_IN_AN_EPOCH).await;
    let second = Anvil::start(CHAIN.get(), SLOTS_IN_AN_EPOCH).await;
    let wallet = deploy_odd_wallet(&first).await;
    assert_eq!(deploy_odd_wallet(&second).await, wallet);
    for anvil in [&first, &second] {
        set_odd_mode(anvil, wallet, OddMode::MagicOnEvenBlock).await;
    }
    let providers = Providers::new(first.url.clone(), second.url.clone()).expect("two nodes");
    let message = message(wallet);
    let signature = sign(&PrivateKeySigner::random(), &message.text());

    assert_eq!(first.head().await, second.head().await);
    let level = prove(&providers, &message, &signature).await;
    assert_ne!(level, Err(ProofError::ProvidersDisagree));
    second.mine(1).await;
    assert_eq!(
        prove(&providers, &message, &signature).await,
        Err(ProofError::ProvidersDisagree)
    );
    first.mine(1).await;
    assert_ne!(
        prove(&providers, &message, &signature).await,
        Err(ProofError::ProvidersDisagree)
    );
}

/// An ERC-6492 signature proves no address without code: not with a call that makes another
/// wallet answer the magic word, not with the key's own signature behind a call that reverts, and
/// not with the suffix alone, after padding, or at the start. No signature at all proves nothing.
#[tokio::test]
async fn an_erc_6492_signature_proves_no_address_without_code() {
    let chain = Chain::start().await;
    let key = PrivateKeySigner::random();
    let stranger = PrivateKeySigner::random();
    // A test wallet answers whatever anyone sets, so a call can make it answer the magic word.
    let wallet = chain.deploy_wallet(stranger.address()).await;
    let reverting = deploy_odd_wallet(&chain.anvil).await;
    set_odd_mode(&chain.anvil, reverting, OddMode::RevertWithReason).await;
    let key_message = message(key.address());
    for (what, signature) in [
        (
            "a stranger's signature behind a call that sets a wallet's answer",
            wrap_erc6492(
                wallet,
                set_answer_call(&MAGIC_WORD),
                &sign(&stranger, &key_message.text()),
            ),
        ),
        (
            "the key's own signature behind a call that reverts",
            wrap_erc6492(reverting, Vec::new(), &sign(&key, &key_message.text())),
        ),
    ] {
        assert_eq!(
            prove(&chain.providers(), &key_message, &signature).await,
            Err(ProofError::NotProven),
            "{what}"
        );
    }

    let padded: Vec<u8> = [0u8; 31]
        .iter()
        .chain(ERC6492_SUFFIX.iter())
        .copied()
        .collect();
    let suffix_first: Vec<u8> = ERC6492_SUFFIX.iter().copied().chain([7; 33]).collect();
    for (what, signature) in [
        ("the suffix alone", ERC6492_SUFFIX.to_vec()),
        ("31 zero bytes and the suffix", padded),
        ("the suffix and 33 bytes after it", suffix_first),
        ("no signature", Vec::new()),
    ] {
        for address in [wallet, key.address(), Address::ZERO] {
            assert_eq!(
                prove(&chain.providers(), &message(address), &signature).await,
                Err(ProofError::NotProven),
                "{what} for {address}"
            );
        }
    }
}

/// A key's signature proves its address only with the byte of its own y parity: the other
/// parity's byte recovers another address, and no last byte makes another key's signature prove
/// it. Neither do 66 bytes, 65 zero bytes, or no signature.
#[tokio::test]
async fn a_key_signature_proves_its_address_with_its_own_parity_only() {
    let chain = Chain::start().await;
    let key = PrivateKeySigner::random();
    let message = message(key.address());
    let own = sign(&key, &message.text());
    let others = sign(&PrivateKeySigner::random(), &message.text());
    assert_eq!(
        prove(&chain.providers(), &message, &own).await,
        Ok(Proof::Key)
    );
    let mut flipped = own.clone();
    flipped[PARITY_BYTE] = if own[PARITY_BYTE] == EVEN_PARITY {
        ODD_PARITY
    } else {
        EVEN_PARITY
    };
    let mut longer = own.clone();
    longer.push(0);
    for (what, signature) in [
        ("the other parity", flipped),
        ("one byte more", longer),
        ("65 zero bytes", vec![0; own.len()]),
        ("no signature", Vec::new()),
    ] {
        assert_eq!(
            prove(&chain.providers(), &message, &signature).await,
            Err(ProofError::NotProven),
            "{what}"
        );
    }
    for v in u8::MIN..=u8::MAX {
        let mut signature = others.clone();
        signature[PARITY_BYTE] = v;
        assert_eq!(
            prove(&chain.providers(), &message, &signature).await,
            Err(ProofError::NotProven),
            "another key's signature with {v}"
        );
    }
}

/// No signature proves the zero address or a precompile.
#[tokio::test]
async fn no_signature_proves_the_zero_address_or_a_precompile() {
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let addresses = [Address::ZERO]
        .into_iter()
        .chain((1..=LAST_PRAGUE_PRECOMPILE).map(Address::with_last_byte))
        .chain([Address::left_padding_from(&P256VERIFY.to_be_bytes())]);
    for address in addresses {
        let message = message(address);
        let key_signature = sign(&owner, &message.text());
        for (what, signature) in [
            ("no signature", Vec::new()),
            ("32 zero bytes", vec![0; 32]),
            ("65 zero bytes", vec![0; key_signature.len()]),
            ("a key's signature", key_signature.clone()),
            ("a long signature", vec![0xab; LONG_SIGNATURE_BYTES]),
            (
                "a signature behind a call of a precompile",
                wrap_erc6492(Address::with_last_byte(1), Vec::new(), &key_signature),
            ),
        ] {
            let proof = prove(&chain.providers(), &message, &signature).await;
            assert!(proof.is_err(), "{address} {what}: {proof:?}");
        }
    }
}

/// The validator's valid answer is the one byte 1: an answer of two bytes that starts with 1
/// proves nothing, though both providers give it.
#[tokio::test]
async fn a_validator_answer_other_than_the_byte_1_proves_nothing() {
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let (wallet, deploy) = chain
        .undeployed_wallet(owner.address(), unique_hash())
        .await;
    let message = message(wallet);
    let signature = chain.wrap_erc6492(deploy, &sign(&owner, &message.text()));
    assert_eq!(
        prove(&chain.providers(), &message, &signature).await,
        Ok(Proof::Undeployed)
    );
    for proxy in [&chain.primary, &chain.secondary] {
        proxy.rewrite(|method, _, result| {
            if method == "eth_call" && *result == json!("0x01") {
                *result = json!("0x0100");
            }
        });
    }
    assert_eq!(
        prove(&chain.providers(), &message, &signature).await,
        Err(ProofError::NotProven)
    );
}

/// Two endpoints of one scheme, host, and port are one provider, whatever their paths, queries,
/// fragments, or user names. Two endpoints that differ only in the port are two providers.
#[test]
fn endpoints_of_one_origin_are_not_two_providers() {
    let endpoint: url::Url = ENDPOINT.parse().expect("url");
    for (name, other) in [
        ("identical", ENDPOINT.to_owned()),
        (
            "a / before the query",
            "https://node.example/v1/key-0123/?apikey=one".to_owned(),
        ),
        ("an empty fragment", format!("{ENDPOINT}#")),
        ("a & at the end of the query", format!("{ENDPOINT}&")),
        (
            "another path",
            "https://node.example/v1/key-4567?apikey=one".to_owned(),
        ),
        (
            "another query",
            "https://node.example/v1/key-0123?apikey=two".to_owned(),
        ),
        (
            "another user name",
            "https://user@node.example/v1/key-0123?apikey=one".to_owned(),
        ),
        (
            "the scheme's default port written out",
            "https://node.example:443/v1/key-4567".to_owned(),
        ),
    ] {
        let other: url::Url = other.parse().expect("url");
        assert!(
            matches!(Providers::new(endpoint.clone(), other), Err(SameOrigin)),
            "{name}"
        );
    }
    let other_port: url::Url = "https://node.example:8443/v1/key-0123?apikey=one"
        .parse()
        .expect("url");
    assert!(Providers::new(endpoint, other_port).is_ok());
}

/// The two providers are asked at once: two answers that each take `HELD_CALL` take less than
/// twice that together.
#[tokio::test]
async fn the_two_providers_are_asked_at_once() {
    assert!(HELD_CALL < PROVIDER_CALL_TIMEOUT);
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let message = message(wallet);
    let signature = sign(&owner, &message.text());
    for proxy in [&chain.primary, &chain.secondary] {
        proxy.delay_calls(HELD_CALL, |method, _| method == "eth_call");
    }
    let started = Instant::now();
    assert_eq!(
        prove(&chain.providers(), &message, &signature).await,
        Ok(Proof::Contract)
    );
    let took = started.elapsed();
    assert!(took < 2 * HELD_CALL, "{took:?}");
}

/// A proof makes one call per provider, on the latest block: for a wallet contract and for an
/// undeployed wallet.
#[tokio::test]
async fn each_chain_read_of_a_proof_is_one_call_on_the_latest_block() {
    let chain = Chain::start().await;
    let owner = PrivateKeySigner::random();
    let wallet = chain.deploy_wallet(owner.address()).await;
    let (undeployed, deploy) = chain
        .undeployed_wallet(owner.address(), unique_hash())
        .await;
    let wallet_message = message(wallet);
    let undeployed_message = message(undeployed);
    for (message, signature, proof) in [
        (
            &wallet_message,
            sign(&owner, &wallet_message.text()),
            Proof::Contract,
        ),
        (
            &undeployed_message,
            chain.wrap_erc6492(deploy, &sign(&owner, &undeployed_message.text())),
            Proof::Undeployed,
        ),
    ] {
        chain.primary.forget_calls();
        chain.secondary.forget_calls();
        assert_eq!(
            prove(&chain.providers(), message, &signature).await,
            Ok(proof)
        );
        for proxy in [&chain.primary, &chain.secondary] {
            let calls = proxy.calls("eth_call");
            assert_eq!(calls.len(), 1, "{calls:?}");
            assert_eq!(calls[0][1], json!("latest"), "{calls:?}");
        }
    }
}

/// Two answers that disagree are logged by their length and first bytes: two answers of
/// `LONG_ANSWER_BYTES` give one warning shorter than `LONGEST_DISAGREEMENT_LINE`, and the proof
/// is refused as with any two answers.
#[tokio::test]
async fn two_long_answers_that_disagree_are_logged_in_short() {
    let chain = Chain::start().await;
    for (proxy, byte) in [(&chain.primary, 0x11u8), (&chain.secondary, 0x22)] {
        let answer = hex::encode_prefixed(vec![byte; LONG_ANSWER_BYTES]);
        proxy.rewrite(move |method, _, result| {
            if method == "eth_call" {
                *result = json!(answer);
            }
        });
    }
    let message = message(unique_address());
    let signature = sign(&PrivateKeySigner::random(), &message.text());
    let logs = ThreadLogs::capture(Level::INFO);
    assert_eq!(
        prove(&chain.providers(), &message, &signature).await,
        Err(ProofError::ProvidersDisagree)
    );
    let text = logs.text();
    let lengths: Vec<usize> = text
        .lines()
        .filter(|line| line.contains(DISAGREEMENT))
        .map(str::len)
        .collect();
    assert_eq!(lengths.len(), 1, "{lengths:?}");
    assert!(lengths[0] < LONGEST_DISAGREEMENT_LINE, "{lengths:?}");
}

/// The validator's init code is the build of the reference source with its pinned settings.
#[test]
fn the_erc_6492_validator_is_the_reference_build() {
    let built = forge_build(ERC6492_DIR, "erc6492", &[VALIDATOR_ARTIFACT]);
    assert!(
        built[0] == VALIDATOR_INIT_CODE,
        "src/wallet_proof/erc6492.rs does not hold the build of erc6492/ValidateSigOffchain.sol; \
         the build is {}",
        alloy_primitives::hex::encode(&built[0])
    );
}
