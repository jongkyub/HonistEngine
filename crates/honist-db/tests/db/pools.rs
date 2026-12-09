//! The two pools take only their own role, and the app set on an HTTP transaction ends with it.

use honist_db::{Db, HttpPool, PoolError, WorkerPool};

use crate::support::{INVALID_TEXT_REPRESENTATION, TestDb, seed_app, seed_engine, sqlstate};

fn assert_wrong_role<T: std::fmt::Debug>(result: Result<T, PoolError>) {
    match result {
        Err(PoolError::WrongRole { .. }) => {}
        other => panic!("expected WrongRole, got {other:?}"),
    }
}

#[tokio::test]
async fn each_pool_takes_only_its_own_role() {
    let db = TestDb::new().await;
    assert_wrong_role(HttpPool::new(db.worker.clone()).await);
    assert_wrong_role(HttpPool::new(db.owner.clone()).await);
    assert_wrong_role(WorkerPool::new(db.http_raw.clone()).await);
    assert_wrong_role(WorkerPool::new(db.owner.clone()).await);
    HttpPool::new(db.http_raw.clone()).await.unwrap();
    WorkerPool::new(db.worker.clone()).await.unwrap();
}

#[tokio::test]
async fn the_app_does_not_survive_into_the_next_transaction_on_the_connection() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let a = seed_app(&db, engine).await;
    let b = seed_app(&db, engine).await;
    let one = db.single_connection_pool(honist_db::HTTP_ROLE).await;
    let http = HttpPool::new(one.clone()).await.unwrap();
    let apps_seen = "SELECT array_agg(id ORDER BY id)::text FROM apps";

    let mut tx = http.begin(a.app).await.unwrap();
    let seen: Option<String> = sqlx::query_scalar(apps_seen)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(seen, Some(format!("{{{}}}", a.app.as_uuid())));
    tx.commit().await.unwrap();

    // The next transaction scoped to another app sees that app alone.
    let mut tx = http.begin(b.app).await.unwrap();
    let seen: Option<String> = sqlx::query_scalar(apps_seen)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(seen, Some(format!("{{{}}}", b.app.as_uuid())));
    // Rolled back, not committed.
    drop(tx);

    // An unscoped transaction on the same connection finds the setting empty, and every policy
    // then fails to read '' as a uuid, so the transaction sees no row of any app.
    let mut tx = one.begin().await.unwrap();
    let setting: Option<String> = sqlx::query_scalar("SELECT current_setting('app.app_id', true)")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(setting.as_deref(), Some(""));
    let result = sqlx::query_scalar::<_, Option<String>>(apps_seen)
        .fetch_one(&mut *tx)
        .await;
    assert_eq!(sqlstate(result), INVALID_TEXT_REPRESENTATION);
}

#[tokio::test]
async fn worker_transactions_see_every_app() {
    let db = TestDb::new().await;
    let engine = seed_engine(&db).await;
    let a = seed_app(&db, engine).await;
    let b = seed_app(&db, engine).await;
    let worker = WorkerPool::new(db.worker.clone()).await.unwrap();
    let mut tx = worker.begin().await.unwrap();
    for order in [a.order, b.order] {
        let found: i64 = sqlx::query_scalar("SELECT count(*) FROM orders WHERE id = $1")
            .bind(Db(order))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(found, 1);
    }
}

#[tokio::test]
async fn a_detached_worker_connection_logs_in_as_the_worker_and_leaves_the_pool() {
    let db = TestDb::new().await;
    let one = db.single_connection_pool(honist_db::WORKER_ROLE).await;
    let worker = WorkerPool::new(one.clone()).await.unwrap();
    let mut detached = worker.detach().await.unwrap();
    let role: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&mut *detached)
        .await
        .unwrap();
    assert_eq!(role, honist_db::WORKER_ROLE);
    let detached_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *detached)
        .await
        .unwrap();
    // The pool of one connection opens a new one, so the detached session is never shared.
    let pooled_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&one)
        .await
        .unwrap();
    assert_ne!(detached_pid, pooled_pid);
}

#[tokio::test]
async fn migrating_again_changes_nothing() {
    let db = TestDb::new().await;
    crate::support::migrate(&db.owner).await;
    crate::support::migrate(&db.owner).await;
}
