//! The live check `just check-kms-live` runs: the vector digests signed through a real AWS KMS key,
//! with the time each signing call took. It needs an AWS account, so `cargo test` skips it.

use std::time::{Duration, Instant};

use alloy_primitives::Address;
use aws_sdk_kms::config::ProvideCredentials;
use aws_sdk_kms::error::DisplayErrorContext;
use honist_keys::{KeySource, OpenKeyError, open_order_signer};

use crate::vectors::{Vectors, contract_recovers};

/// The id or ARN of an `ECC_SECG_P256K1` `SIGN_VERIFY` KMS key.
const KEY_ID_VAR: &str = "HONIST_KMS_KEY_ID";

/// The fewest signing calls the check times. Each round signs every vector order and then the
/// retire data, 3 calls, so the check makes 7 rounds and 21 calls.
const MIN_CALLS: usize = 20;

#[tokio::test]
#[ignore = "needs a real AWS KMS key and credentials; run `just check-kms-live`"]
async fn kms_live_signs_the_vector_digests() {
    let key_id = std::env::var(KEY_ID_VAR).unwrap_or_else(|_| {
        panic!("set {KEY_ID_VAR} to the id or ARN of an ECC_SECG_P256K1 SIGN_VERIFY KMS key")
    });
    let source = KeySource::aws_kms(key_id.clone()).await;
    if let KeySource::AwsKms { aws, .. } = &source {
        assert!(
            aws.region().is_some(),
            "the AWS SDK found no region: set AWS_REGION or a region in the AWS profile"
        );
        let credentials = aws
            .credentials_provider()
            .expect("the default chain sets a credentials provider");
        if let Err(error) = credentials.provide_credentials().await {
            panic!(
                "the AWS SDK default chain found no credentials: {}",
                DisplayErrorContext(error)
            );
        }
    }

    // The key's address is not known before it is opened, so the first opening names a signer
    // no key has and takes the key's address from the refusal.
    let vectors = Vectors::load();
    let address = match open_order_signer(source, vectors.deployment(Address::ZERO)).await {
        Err(OpenKeyError::SignerMismatch(mismatch)) => mismatch.key_address,
        Err(error) => panic!("{error}"),
        Ok(_) => panic!("opened a signer for the zero address"),
    };
    let source = KeySource::aws_kms(key_id).await;
    let signer = open_order_signer(source, vectors.deployment(address))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(signer.deployment().retire_digest(), vectors.retire.digest());

    let mut call_times = Vec::new();
    while call_times.len() < MIN_CALLS {
        for order in &vectors.orders {
            let start = Instant::now();
            let signed = signer
                .sign_order(order.terms())
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            call_times.push(start.elapsed());
            assert_eq!(signed.terms_digest(), order.digest());
            assert_eq!(
                contract_recovers(signed.signature(), order.digest()),
                Some(address)
            );
        }
        let start = Instant::now();
        let retire = signer.sign_retire().await.unwrap_or_else(|e| panic!("{e}"));
        call_times.push(start.elapsed());
        assert_eq!(
            contract_recovers(&retire, vectors.retire.digest()),
            Some(address)
        );
    }
    report(address, &mut call_times);
}

fn report(address: Address, call_times: &mut [Duration]) {
    call_times.sort();
    let median = call_times[call_times.len() / 2];
    let slowest = call_times[call_times.len() - 1];
    println!(
        "KMS key {address}: {} signing calls through OrderSigner, median {median:?}, slowest {slowest:?}",
        call_times.len()
    );
}
