//! One reader per chain: a second reader of a chain cannot start while the first holds the
//! chain's lock, a reader of another chain can, and a reader whose connection closed writes
//! nothing more. Every test's database also refuses a fingerprint write from a session without
//! the chain's lock (`support::WRITER_HOLDS_LOCK_SQL`).

use honist_chain::{ReaderError, StartError};

use crate::support::anvil::FAR_FINALIZED;
use crate::support::{CHAIN, OTHER_CHAIN, TestChain, TestDb};

const MINED: u64 = 5;

#[tokio::test]
async fn a_second_reader_of_a_chain_cannot_start_while_a_reader_of_another_chain_can() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let other = TestChain::start(OTHER_CHAIN, FAR_FINALIZED).await;
    for test_chain in [&chain, &other] {
        let (emitter, deployed) = test_chain.anvil.deploy_emitter().await;
        db.add_contract(test_chain.id, emitter, deployed).await;
        test_chain.anvil.mine(MINED).await;
    }
    let mut first = db.start_reader(&chain).await.expect("start");

    match db.start_reader(&chain).await {
        Err(error @ StartError::AlreadyRunning { .. }) => {
            assert!(
                error.to_string().contains(&CHAIN.get().to_string()),
                "{error}"
            );
        }
        other => panic!("expected AlreadyRunning, got {other:?}"),
    }

    // Both chains' readers run side by side, and each stores its own chain.
    let mut second = db.start_reader(&other).await.expect("start");
    first.poll().await.expect("poll");
    second.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(1).await);
    assert_eq!(db.stored(OTHER_CHAIN).await, other.blocks(1).await);
    assert!(matches!(
        db.start_reader(&chain).await,
        Err(StartError::AlreadyRunning { .. })
    ));
}

#[tokio::test]
async fn a_reader_whose_connection_closed_writes_nothing_more() {
    let db = TestDb::new().await;
    let chain = TestChain::start(CHAIN, FAR_FINALIZED).await;
    let (emitter, deployed) = chain.anvil.deploy_emitter().await;
    db.add_contract(CHAIN, emitter, deployed).await;
    let mut reader = db.start_reader(&chain).await.expect("start");
    reader.poll().await.expect("poll");
    let stored = db.stored(CHAIN).await;

    // The session that holds the chain's one-key lock in this test's database is the reader's.
    // pg_locks lists the locks of every database on the server.
    let ended: bool = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid) FROM pg_locks \
         WHERE locktype = 'advisory' AND objsubid = 1 AND classid = 0 AND objid = $1 \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    )
    .bind(i64::try_from(CHAIN.get()).expect("fits"))
    .fetch_one(&db.superuser)
    .await
    .expect("terminate the reader's session");
    assert!(ended);
    chain.anvil.mine(MINED).await;
    for _ in 0..2 {
        assert!(matches!(reader.poll().await, Err(ReaderError::Database(_))));
        assert_eq!(db.stored(CHAIN).await, stored);
    }

    let mut next = db.start_reader_when_free(&chain).await;
    next.poll().await.expect("poll");
    assert_eq!(db.stored(CHAIN).await, chain.blocks(deployed).await);
}
