//! `honist contract add`: checks the worker role's connection and the schema as `honist run` does,
//! compares the deployed contract's `SIGNER()` with the command's and its code hash with the hash
//! that this release's checkout contract has at that address with that signer, checks that both
//! providers have the deployed block, adds a checkout contract row, checks the deployed contract
//! through both providers, and puts the row into use only when every check passes
//! (`docs/checkout-contract.md`, "How the engine checks a new checkout contract").

use std::process::ExitCode;
use std::str::FromStr;

use alloy_primitives::{Address, B256};
use honist_checkout::{ChainId, CheckoutDeployment};
use honist_db::Db;
use honist_keys::open_order_signer;
use sqlx::PgPool;

use crate::checks::{self, Check, OnChain, PoolNotes, Refusal};
use crate::settings::ContractSettings;

/// The worker connections `contract add` uses: one at a time.
const POOL_SIZE: u32 = 1;

pub const ADDRESS: &str = "--address";
pub const SIGNER: &str = "--signer";
pub const DEPLOYED_BLOCK: &str = "--deployed-block";

/// The flags of `contract add`.
const FLAGS: [&str; 3] = [ADDRESS, SIGNER, DEPLOYED_BLOCK];

/// The row `contract add` puts into use, from the command line.
#[derive(Debug)]
pub struct NewContract {
    pub address: Address,
    pub signer: Address,
    pub deployed_block: u64,
}

/// Why the command line is not one `contract add` takes. No variant holds an argument's text.
#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    #[error("{0} is missing")]
    Missing(&'static str),
    #[error("{flag} is not {expected}")]
    Malformed {
        flag: &'static str,
        expected: &'static str,
    },
    #[error("{0} takes its value as the next argument, not after =")]
    Joined(&'static str),
    #[error("argument {0} after `honist contract add` is not one of its flags")]
    Unknown(usize),
}

impl NewContract {
    /// Reads `--address A --signer S --deployed-block N`, in any order.
    pub fn parse(args: &[&str]) -> Result<Self, UsageError> {
        let mut address = None;
        let mut signer = None;
        let mut deployed_block = None;
        let mut args = args.iter().copied().enumerate();
        while let Some((index, flag)) = args.next() {
            let value = args.next().map(|(_, value)| value);
            match flag {
                ADDRESS => address = Some(value_of(ADDRESS, value, "an address")?),
                SIGNER => signer = Some(value_of(SIGNER, value, "an address")?),
                DEPLOYED_BLOCK => {
                    deployed_block = Some(value_of(DEPLOYED_BLOCK, value, "a block number")?);
                }
                other => {
                    return Err(crate::joined_flag(other, &FLAGS)
                        .map_or(UsageError::Unknown(index + 1), UsageError::Joined));
                }
            }
        }
        Ok(Self {
            address: address.ok_or(UsageError::Missing(ADDRESS))?,
            signer: signer.ok_or(UsageError::Missing(SIGNER))?,
            deployed_block: deployed_block.ok_or(UsageError::Missing(DEPLOYED_BLOCK))?,
        })
    }
}

fn value_of<T: FromStr>(
    flag: &'static str,
    value: Option<&str>,
    expected: &'static str,
) -> Result<T, UsageError> {
    value
        .ok_or(UsageError::Missing(flag))?
        .parse()
        .map_err(|_| UsageError::Malformed { flag, expected })
}

pub async fn add(contract: NewContract) -> ExitCode {
    let mut notes = PoolNotes::default();
    match checked_add(contract, &mut notes).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(refusal) => {
            notes
                .explain(refusal)
                .log("the checkout contract row is not put into use");
            ExitCode::FAILURE
        }
    }
}

async fn checked_add(contract: NewContract, notes: &mut PoolNotes) -> Result<(), Refusal> {
    let settings =
        ContractSettings::read().map_err(|error| Refusal::new(Check::Settings, error))?;
    let chain = settings.chain.chain;
    let token = settings.chain.token;
    let (_, _, providers) = checks::providers(&settings.chain).await?;
    let (worker, _) = checks::command_worker(&settings.worker_database, POOL_SIZE, notes).await?;
    let deployment = CheckoutDeployment {
        chain_id: chain,
        contract: contract.address,
        signer: contract.signer,
    };
    // The code this release's checkout contract has at that address with that signer, so the code
    // of any other contract fails, also one that answers every other check as this one does.
    let code_hash = deployment
        .expected_code_hash()
        .map_err(|error| Refusal::new(Check::ContractCodeHash, error))?;
    // A signer, a code hash, or a deployed block that the chain does not confirm stops the
    // command before it writes the row: only the database's owner could remove that row, and the
    // same command with the right value would find a row with other fields.
    checks::signer_on_chain(&providers, &deployment).await?;
    checks::code_on_chain(&providers, contract.address, code_hash).await?;
    checks::deployed_block_on_chain(&providers, contract.deployed_block).await?;
    let row = insert(&worker, chain, &contract, code_hash).await?;
    match row {
        Stored::InUse => {
            tracing::info!(
                chain = chain.get(),
                contract = %contract.address,
                "the checkout contract row is already in use"
            );
            return Ok(());
        }
        Stored::NotInUse(id) => {
            // The engine's signing key must be the deployment's signer: the key's address is
            // compared here, and the contract's `SIGNER()` below.
            open_order_signer(settings.signing_key.source().await, deployment)
                .await
                .map_err(|error| Refusal::new(Check::SigningKey, error))?;
            let on_chain =
                checks::contract_on_chain(&providers, &deployment, code_hash, token.address)
                    .await?;
            match on_chain {
                OnChain::Matches => put_into_use(&worker, chain, id).await?,
                OnChain::Retired => {
                    return Err(Refusal::new(
                        Check::ContractRetired,
                        format!(
                            "both providers read retired() of {} as true",
                            contract.address
                        ),
                    ));
                }
            }
        }
    }
    tracing::info!(
        chain = chain.get(),
        contract = %contract.address,
        "the checkout contract row is in use, and the row in use before it is retired"
    );
    Ok(())
}

/// What the database holds for the new contract's address after the insert.
enum Stored {
    InUse,
    NotInUse(i64),
}

type StoredColumns = (i64, Db<Address>, i64, Db<B256>, bool, bool);

/// Adds the row with `code_hash` as its expected code hash, or finds the row an earlier `contract
/// add` of the same address added. A row with other fields, or a retired row, is refused: a
/// retired contract never comes back.
async fn insert(
    worker: &PgPool,
    chain: ChainId,
    contract: &NewContract,
    code_hash: B256,
) -> Result<Stored, Refusal> {
    let database =
        |error: sqlx::Error| Refusal::new(Check::CheckoutContract, checks::statement_error(&error));
    let deployed_block = i64::try_from(contract.deployed_block).map_err(|_| {
        Refusal::new(
            Check::CheckoutContract,
            format!("{DEPLOYED_BLOCK} is above {}", i64::MAX),
        )
    })?;
    sqlx::query(
        "INSERT INTO checkout_contracts (chain_id, address, signer, deployed_block, code_hash) \
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (chain_id, address) DO NOTHING",
    )
    .bind(Db(chain))
    .bind(Db(contract.address))
    .bind(Db(contract.signer))
    .bind(deployed_block)
    .bind(Db(code_hash))
    .execute(worker)
    .await
    .map_err(database)?;
    let (id, signer, block, stored_hash, verified, retired): StoredColumns = sqlx::query_as(
        "SELECT id, signer, deployed_block, code_hash, verified_at IS NOT NULL, \
         retired_at IS NOT NULL FROM checkout_contracts WHERE chain_id = $1 AND address = $2",
    )
    .bind(Db(chain))
    .bind(Db(contract.address))
    .fetch_one(worker)
    .await
    .map_err(database)?;
    if (signer.0, block, stored_hash.0) != (contract.signer, deployed_block, code_hash) {
        return Err(Refusal::new(
            Check::CheckoutContract,
            format!(
                "chain {} already has a row for {} with signer {}, deployed block {block}, and \
                 code hash {}",
                chain.get(),
                contract.address,
                signer.0,
                stored_hash.0
            ),
        ));
    }
    match (verified, retired) {
        (_, true) => Err(Refusal::new(
            Check::CheckoutContract,
            format!("the row for {} is retired", contract.address),
        )),
        (true, false) => Ok(Stored::InUse),
        (false, false) => Ok(Stored::NotInUse(id)),
    }
}

/// In one transaction, marks the new row checked, which puts it into use, and retires the row in
/// use before it. The database checks at commit that one row at most is in use on the chain.
async fn put_into_use(worker: &PgPool, chain: ChainId, id: i64) -> Result<(), Refusal> {
    let database =
        |error: sqlx::Error| Refusal::new(Check::CheckoutContract, checks::statement_error(&error));
    let mut tx = worker.begin().await.map_err(database)?;
    sqlx::query(
        "UPDATE checkout_contracts SET retired_at = now() \
         WHERE chain_id = $1 AND id <> $2 AND verified_at IS NOT NULL AND retired_at IS NULL",
    )
    .bind(Db(chain))
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(database)?;
    sqlx::query("UPDATE checkout_contracts SET verified_at = now() WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(database)?;
    tx.commit().await.map_err(database)
}
