//! The engine's Postgres storage: the schema in `migrations/`, the two connection pools of
//! `docs/adr/0002-row-level-security-on-http-path-only.md`, and [`Db`], the stored form of the
//! domain types. `roles.sql` creates the database roles, once per server, before the first
//! migration.

mod codec;

pub use codec::Db;

use std::ops::{Deref, DerefMut};

use sqlx::migrate::{MigrateError, Migrator};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

/// The role every HTTP request uses. Row-level security shows it one app per transaction.
pub const HTTP_ROLE: &str = "honist_http";

/// The role of chain reading and message delivery, which work across apps.
pub const WORKER_ROLE: &str = "honist_worker";

/// The setting each row-level security policy compares a row's app with.
const APP_SETTING: &str = "app.app_id";

/// The migrations in `migrations/`. The engine compares their versions and checksums with the
/// migration history of the database it runs on.
pub static MIGRATOR: Migrator = sqlx::migrate!();

/// Applies every migration the database does not have yet. `owner` logs in as the role that
/// owns the database, `honist_owner` in `roles.sql`.
pub async fn migrate(owner: &PgPool) -> Result<(), MigrateError> {
    MIGRATOR.run(owner).await
}

/// An app's id: the `apps.id` every app-owned row carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AppId(Uuid);

impl AppId {
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(
        "the pool logs in as {actual} (superuser: {superuser}, bypasses row-level security: \
         {bypasses_rls}), not as {expected}"
    )]
    WrongRole {
        expected: &'static str,
        actual: String,
        superuser: bool,
        bypasses_rls: bool,
    },
}

/// Connections for HTTP requests. A transaction sees the rows of one app only.
#[derive(Clone, Debug)]
pub struct HttpPool(PgPool);

impl HttpPool {
    /// Takes a pool that logs in as `honist_http`, and refuses any other: a role that bypasses
    /// row-level security would show every app's rows to every request.
    pub async fn new(pool: PgPool) -> Result<Self, PoolError> {
        check_role(&pool, HTTP_ROLE, false).await?;
        Ok(Self(pool))
    }

    /// Begins a transaction that sees only `app`'s rows. `set_config(.., true)` is `SET LOCAL`
    /// with a bound value, so the app ends with the transaction, committed or not, and a pooled
    /// connection never carries it into the next request.
    pub async fn begin(&self, app: AppId) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
        let mut tx = self.0.begin().await?;
        sqlx::query("SELECT set_config($1, $2, true)")
            .bind(APP_SETTING)
            .bind(app.as_uuid().to_string())
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }
}

/// Connections for chain reading and message delivery. A transaction sees every app's rows.
#[derive(Clone, Debug)]
pub struct WorkerPool(PgPool);

impl WorkerPool {
    /// Takes a pool that logs in as `honist_worker`, and refuses any other: without its bypass of
    /// row-level security the chain reader would see no orders and match no payment.
    pub async fn new(pool: PgPool) -> Result<Self, PoolError> {
        check_role(&pool, WORKER_ROLE, true).await?;
        Ok(Self(pool))
    }

    pub async fn begin(&self) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
        self.0.begin().await
    }

    /// Takes one connection out of the pool for good. The pool never hands it to another caller,
    /// so a session-level lock taken on it lasts exactly as long as the connection.
    pub async fn detach(&self) -> Result<WorkerConnection, sqlx::Error> {
        Ok(WorkerConnection(self.0.acquire().await?.detach()))
    }
}

/// One `honist_worker` connection of its own, from [`WorkerPool::detach`].
#[derive(Debug)]
pub struct WorkerConnection(PgConnection);

impl Deref for WorkerConnection {
    type Target = PgConnection;
    fn deref(&self) -> &PgConnection {
        &self.0
    }
}

impl DerefMut for WorkerConnection {
    fn deref_mut(&mut self) -> &mut PgConnection {
        &mut self.0
    }
}

async fn check_role(
    pool: &PgPool,
    expected: &'static str,
    bypasses_rls: bool,
) -> Result<(), PoolError> {
    let (actual, superuser, actual_bypasses_rls): (String, bool, bool) = sqlx::query_as(
        "SELECT rolname::text, rolsuper, rolbypassrls FROM pg_roles WHERE rolname = current_user",
    )
    .fetch_one(pool)
    .await?;
    if !is_expected_role(
        expected,
        bypasses_rls,
        &actual,
        superuser,
        actual_bypasses_rls,
    ) {
        return Err(PoolError::WrongRole {
            expected,
            actual,
            superuser,
            bypasses_rls: actual_bypasses_rls,
        });
    }
    Ok(())
}

/// A superuser bypasses row-level security whatever its other attributes, so it is never the
/// expected role.
fn is_expected_role(
    expected: &str,
    expected_bypasses_rls: bool,
    actual: &str,
    superuser: bool,
    bypasses_rls: bool,
) -> bool {
    actual == expected && !superuser && bypasses_rls == expected_bypasses_rls
}

#[cfg(test)]
mod tests {
    use super::{HTTP_ROLE, WORKER_ROLE, is_expected_role};

    // The shared test server holds one honist_http and one honist_worker, neither a superuser,
    // so the database tests cannot log in as a wrong version of either. These cover that case.
    #[test]
    fn a_pool_takes_its_role_only_without_superuser_and_with_its_bypass() {
        for (expected, bypasses) in [(HTTP_ROLE, false), (WORKER_ROLE, true)] {
            assert!(is_expected_role(
                expected, bypasses, expected, false, bypasses
            ));
            assert!(!is_expected_role(
                expected, bypasses, expected, true, bypasses
            ));
            assert!(!is_expected_role(
                expected, bypasses, expected, false, !bypasses
            ));
            assert!(!is_expected_role(
                expected,
                bypasses,
                "honist_owner",
                false,
                bypasses
            ));
        }
    }
}
