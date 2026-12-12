//! `honist_db::migrate`, which `honist migrate` runs in production. Every other test of this crate
//! starts from a copy of honist-test-db's template, which that crate builds with the migrations
//! themselves, so this is the test that runs `honist_db::migrate` on an empty database.

use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, Connection, PgConnection};

use crate::support::{OWNER_ROLE, admin};

const MIGRATED_PREFIX: &str = "honist_test_migrated_";
const COPY_PREFIX: &str = "honist_test_copy_";

/// The copy holds the crate's own migrations even when the mutation script names a changed copy
/// in HONIST_DB_TEST_MIGRATIONS, because `honist_db::migrate` applies only its own.
#[tokio::test]
async fn migrate_makes_on_an_empty_database_what_a_copy_of_the_template_holds() {
    let admin = admin();
    let migrated = honist_test_db::empty_database(&admin, MIGRATED_PREFIX).await;
    let owner = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(admin.clone().username(OWNER_ROLE).database(&migrated))
        .await
        .expect("connect as the owner");
    honist_db::migrate(&owner)
        .await
        .expect("honist_db::migrate");
    owner.close().await;
    let copy =
        honist_test_db::migrated_database(&admin, COPY_PREFIX, &honist_test_db::MIGRATIONS).await;

    honist_test_db::assert_same_database(&admin, &copy, &migrated).await;

    let mut conn = PgConnection::connect_with(&admin)
        .await
        .expect("connect as the superuser");
    for database in [&copy, &migrated] {
        sqlx::query(AssertSqlSafe(format!(
            "DROP DATABASE {database} WITH (FORCE)"
        )))
        .execute(&mut conn)
        .await
        .expect("DROP DATABASE");
    }
}
