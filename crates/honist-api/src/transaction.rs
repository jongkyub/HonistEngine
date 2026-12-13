//! How the API ends a transaction: on every path, before the reply. A transaction dropped without
//! an end sends its `ROLLBACK` from the task the pool runs once the handler has returned, so the
//! reply could reach the client while the connection is still in the transaction.

use sqlx::{Postgres, Transaction};

/// Rolls `tx` back and returns `result`. When `result` is an error, the reply is that error, also
/// when the rollback fails.
pub(crate) async fn roll_back<T, E: From<sqlx::Error>>(
    tx: Transaction<'static, Postgres>,
    result: Result<T, E>,
) -> Result<T, E> {
    let ended = tx.rollback().await;
    let value = result?;
    ended?;
    Ok(value)
}

/// Commits `tx` when `result` holds a value and rolls it back when `result` is an error, then
/// returns `result`.
pub(crate) async fn commit_or_roll_back<T, E: From<sqlx::Error>>(
    tx: Transaction<'static, Postgres>,
    result: Result<T, E>,
) -> Result<T, E> {
    match result {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(error) => roll_back(tx, Err(error)).await,
    }
}
