//! `honist migrate`: applies the schema as the database's owner role and adds the token row of
//! every chain in `KNOWN_TOKENS`. It is the only command that takes the owner role's URL.

use std::process::ExitCode;

use honist_db::Db;
use sqlx::PgPool;

use crate::checks::{self, Check, PoolNotes, Refusal};
use crate::settings::MigrateSettings;
use crate::tokens::KNOWN_TOKENS;

/// The owner connections `migrate` uses: one at a time.
const POOL_SIZE: u32 = 1;

pub async fn migrate() -> ExitCode {
    let mut notes = PoolNotes::default();
    match apply(&mut notes).await {
        Ok(()) => {
            tracing::info!("the schema is applied and the token rows are in place");
            ExitCode::SUCCESS
        }
        Err(refusal) => {
            notes.explain(refusal).log("the migration stopped");
            ExitCode::FAILURE
        }
    }
}

async fn apply(notes: &mut PoolNotes) -> Result<(), Refusal> {
    let settings = MigrateSettings::read().map_err(|error| Refusal::new(Check::Settings, error))?;
    let owner = checks::connect("owner", &settings.owner_database, POOL_SIZE, notes).await?;
    // A migration error holds the server's message or a migration version, never the URL.
    honist_db::migrate(&owner)
        .await
        .map_err(|error| Refusal::new(Check::Schema, error))?;
    grant_history(&owner).await?;
    for token in KNOWN_TOKENS {
        sqlx::query(
            "INSERT INTO tokens (chain_id, address, decimals) VALUES ($1, $2, $3) \
             ON CONFLICT (chain_id, address) DO NOTHING",
        )
        .bind(Db(token.chain))
        .bind(Db(token.address))
        .bind(i16::from(token.decimals))
        .execute(&owner)
        .await
        .map_err(|error| Refusal::new(Check::Token, checks::statement_error(&error)))?;
    }
    Ok(())
}

/// Lets the worker role read the migration history, which `honist run` compares with the
/// migrations it was built with. sqlx creates the history table outside the migrations, so no
/// migration grants on it.
async fn grant_history(owner: &PgPool) -> Result<(), Refusal> {
    // The role is `honist_db::WORKER_ROLE`.
    sqlx::query("GRANT SELECT ON _sqlx_migrations TO honist_worker")
        .execute(owner)
        .await
        .map_err(|error| Refusal::new(Check::Schema, checks::statement_error(&error)))?;
    Ok(())
}
