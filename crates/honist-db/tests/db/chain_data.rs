//! Chain data: each new block fingerprint extends the stored chain by one block and carries its
//! time, a delete leaves no hole in the stored chain, writes of one chain run one at a time, and a
//! checkout contract row goes into use and out of it once, with at most one row in use per chain at
//! commit.

use alloy_primitives::B256;
use honist_checkout::{ChainId, Deadline};
use honist_db::{Db, WORKER_ROLE};
use sqlx::postgres::PgQueryResult;
use sqlx::{AssertSqlSafe, PgConnection};

use crate::support::{
    CHAIN, ContractTime, NOT_NULL_VIOLATION, OTHER_CHAIN, SNAPSHOT_LEVELS, TestDb, begin_at,
    constraint, insert_contract, insert_fingerprint, seed_engine, seed_engine_on,
    set_contract_time, sqlstate, unique_address, unique_hash, wait_until_blocked,
};

/// Rule 22: a fingerprint carries its block's time in unix seconds, any uint64.
#[tokio::test]
async fn a_fingerprint_carries_its_block_time() {
    let db = TestDb::new().await;
    let insert = |number: i64, time: Option<&'static str>| {
        let columns = if time.is_some() { ", block_time" } else { "" };
        let value = time.map(|t| format!(", {t}")).unwrap_or_default();
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO block_fingerprints (chain_id, number, hash, parent_hash{columns}) \
             VALUES ($1, $2, $3, $4{value})"
        )))
        .bind(Db(CHAIN))
        .bind(number)
        .bind(Db(unique_hash()))
        .bind(Db(unique_hash()))
        .execute(&db.worker)
    };
    assert_eq!(sqlstate(insert(1, None).await), NOT_NULL_VIOLATION);
    assert_eq!(constraint(insert(1, Some("-1")).await), "uint64_range");
    insert(1, Some("18446744073709551615")).await.unwrap();
    let stored: Db<Deadline> = sqlx::query_scalar(
        "SELECT block_time FROM block_fingerprints WHERE chain_id = $1 AND number = 1",
    )
    .bind(Db(CHAIN))
    .fetch_one(&db.worker)
    .await
    .unwrap();
    assert_eq!(stored, Db(Deadline::from_unix_seconds(u64::MAX)));
}

/// Rule 23: the first row of a chain may have any number, and each later row is the next number
/// after the chain's highest stored one, with that row's hash as its parent hash.
#[tokio::test]
async fn a_new_fingerprint_extends_the_stored_chain_by_one_block() {
    let db = TestDb::new().await;
    let first = unique_hash();
    insert_fingerprint(&db.worker, CHAIN, 100, first, unique_hash())
        .await
        .unwrap();
    for number in [99, 100, 102] {
        assert_eq!(
            constraint(insert_fingerprint(&db.worker, CHAIN, number, unique_hash(), first).await),
            "block_fingerprints_next_number",
            "{number}"
        );
    }
    assert_eq!(
        constraint(insert_fingerprint(&db.worker, CHAIN, 101, unique_hash(), unique_hash()).await),
        "block_fingerprints_parent_hash"
    );
    let second = unique_hash();
    insert_fingerprint(&db.worker, CHAIN, 101, second, first)
        .await
        .unwrap();

    // Each chain has its own tip.
    insert_fingerprint(&db.worker, OTHER_CHAIN, 7, unique_hash(), unique_hash())
        .await
        .unwrap();

    // A reorg deletes the replaced tip, and the replacement block follows the split point.
    sqlx::query("DELETE FROM block_fingerprints WHERE chain_id = $1 AND number = 101")
        .bind(Db(CHAIN))
        .execute(&db.worker)
        .await
        .unwrap();
    let replacement = unique_hash();
    insert_fingerprint(&db.worker, CHAIN, 101, replacement, first)
        .await
        .unwrap();

    // One statement may add several blocks in order.
    let (third, fourth) = (unique_hash(), unique_hash());
    sqlx::query(
        "INSERT INTO block_fingerprints (chain_id, number, hash, parent_hash, block_time) \
         VALUES ($1, 102, $2, $3, 0), ($1, 103, $4, $2, 0)",
    )
    .bind(Db(CHAIN))
    .bind(Db(third))
    .bind(Db(replacement))
    .bind(Db(fourth))
    .execute(&db.worker)
    .await
    .unwrap();
    let tip: (i64, Db<B256>) = sqlx::query_as(
        "SELECT number, hash FROM block_fingerprints WHERE chain_id = $1 ORDER BY number DESC LIMIT 1",
    )
    .bind(Db(CHAIN))
    .fetch_one(&db.worker)
    .await
    .unwrap();
    assert_eq!(tip, (103, Db(fourth)));
}

/// Rule 23 between two transactions: the second waits for the first's lock on the chain, then
/// reads the first's block as the tip, so only one block of each number is stored.
#[tokio::test]
async fn two_transactions_store_one_block_per_number() {
    let db = TestDb::new().await;
    let tip = unique_hash();
    insert_fingerprint(&db.worker, CHAIN, 1, tip, unique_hash())
        .await
        .unwrap();
    let mut first = db.worker.begin().await.unwrap();
    insert_fingerprint(&mut *first, CHAIN, 2, unique_hash(), tip)
        .await
        .unwrap();
    let worker = db.worker.clone();
    let second = tokio::spawn(async move {
        let mut tx = worker.begin().await?;
        insert_fingerprint(&mut *tx, CHAIN, 2, unique_hash(), tip).await?;
        tx.commit().await
    });
    wait_until_blocked(&db, &second).await;
    first.commit().await.unwrap();
    assert_eq!(
        constraint(second.await.unwrap()),
        "block_fingerprints_next_number"
    );
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM block_fingerprints WHERE chain_id = $1 AND number = 2",
    )
    .bind(Db(CHAIN))
    .fetch_one(&db.worker)
    .await
    .unwrap();
    assert_eq!(stored, 1);
}

/// The blocks a test stores on `CHAIN`. `OTHER_CHAIN` holds one more block on each side and a
/// block of each of these numbers, so a check that read another chain's rows would find them.
const FIRST: i64 = 100;
const LAST: i64 = 103;
/// How long a write may wait for a lock before the database refuses it.
const LOCK_TIMEOUT_MS: u64 = 1_000;

/// Stores blocks `first` to `last` of `chain`, each the parent of the next, and returns their
/// hashes in order.
async fn store_chain(db: &TestDb, chain: ChainId, first: i64, last: i64) -> Vec<B256> {
    let mut hashes = Vec::new();
    let mut parent = unique_hash();
    for number in first..=last {
        let hash = unique_hash();
        insert_fingerprint(&db.worker, chain, number, hash, parent)
            .await
            .unwrap();
        hashes.push(hash);
        parent = hash;
    }
    hashes
}

async fn delete_block(
    conn: &mut PgConnection,
    chain: ChainId,
    number: i64,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query("DELETE FROM block_fingerprints WHERE chain_id = $1 AND number = $2")
        .bind(Db(chain))
        .bind(number)
        .execute(conn)
        .await
}

/// Deletes the blocks of `numbers` in one statement.
async fn delete_blocks(
    conn: &mut PgConnection,
    chain: ChainId,
    numbers: &[i64],
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query("DELETE FROM block_fingerprints WHERE chain_id = $1 AND number = ANY($2)")
        .bind(Db(chain))
        .bind(numbers)
        .execute(conn)
        .await
}

async fn stored_numbers(db: &TestDb, chain: ChainId) -> Vec<i64> {
    sqlx::query_scalar("SELECT number FROM block_fingerprints WHERE chain_id = $1 ORDER BY number")
        .bind(Db(chain))
        .fetch_all(&db.worker)
        .await
        .unwrap()
}

/// At commit, a deleted fingerprint whose number is not stored again has no stored block of its
/// chain both below it and above it. A reorg deletes from the tip down and stores new blocks, a
/// prune deletes from the lowest block up, each in any statement order, and a whole chain may go.
#[tokio::test]
async fn a_delete_leaves_no_hole_in_the_stored_chain() {
    let db = TestDb::new().await;
    store_chain(&db, OTHER_CHAIN, FIRST - 1, LAST + 1).await;
    let hashes = store_chain(&db, CHAIN, FIRST, LAST).await;

    let mut tx = db.worker.begin().await.unwrap();
    delete_block(&mut tx, CHAIN, FIRST + 1).await.unwrap();
    assert_eq!(constraint(tx.commit().await), "block_fingerprints_no_gap");

    // The two highest blocks, the lower one first.
    let mut tx = db.worker.begin().await.unwrap();
    delete_block(&mut tx, CHAIN, LAST - 1).await.unwrap();
    delete_block(&mut tx, CHAIN, LAST).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(stored_numbers(&db, CHAIN).await, [FIRST, FIRST + 1]);

    // A reorg of the tip that stores its number again, and two blocks above it.
    let mut tx = db.worker.begin().await.unwrap();
    delete_block(&mut tx, CHAIN, FIRST + 1).await.unwrap();
    let mut parent = hashes[0];
    for number in FIRST + 1..=LAST {
        let hash = unique_hash();
        insert_fingerprint(&mut *tx, CHAIN, number, hash, parent)
            .await
            .unwrap();
        parent = hash;
    }
    tx.commit().await.unwrap();
    assert_eq!(
        stored_numbers(&db, CHAIN).await,
        (FIRST..=LAST).collect::<Vec<_>>()
    );

    // A prune of the two lowest blocks, the higher one first.
    let mut tx = db.worker.begin().await.unwrap();
    delete_block(&mut tx, CHAIN, FIRST + 1).await.unwrap();
    delete_block(&mut tx, CHAIN, FIRST).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(stored_numbers(&db, CHAIN).await, [LAST - 1, LAST]);

    // The whole chain, and a new first block of any number.
    sqlx::query("DELETE FROM block_fingerprints WHERE chain_id = $1")
        .bind(Db(CHAIN))
        .execute(&db.worker)
        .await
        .unwrap();
    insert_fingerprint(&db.worker, CHAIN, FIRST - 1, unique_hash(), unique_hash())
        .await
        .unwrap();
    assert_eq!(
        stored_numbers(&db, OTHER_CHAIN).await,
        (FIRST - 1..=LAST + 1).collect::<Vec<_>>()
    );
}

/// The highest block of the longer chain stored by the test below. Its three middle blocks, from
/// `RUN_LOW` to `RUN_HIGH`, have block `FIRST` below them and two blocks above them.
const LONG_LAST: i64 = LAST + 2;
const RUN_LOW: i64 = FIRST + 1;
const RUN_MIDDLE: i64 = FIRST + 2;
const RUN_HIGH: i64 = FIRST + 3;

/// What a delete of neighbouring middle blocks does in one transaction: each case lists its
/// statements in order, and each statement the numbers it deletes.
const NEIGHBOUR_DELETES: [(&str, &[&[i64]]); 7] = [
    ("two blocks in one statement", &[&[RUN_LOW, RUN_MIDDLE]]),
    ("two blocks, the lower first", &[&[RUN_LOW], &[RUN_MIDDLE]]),
    ("two blocks, the higher first", &[&[RUN_MIDDLE], &[RUN_LOW]]),
    (
        "three blocks in one statement",
        &[&[RUN_LOW, RUN_MIDDLE, RUN_HIGH]],
    ),
    (
        "three blocks, the lowest first",
        &[&[RUN_LOW], &[RUN_MIDDLE], &[RUN_HIGH]],
    ),
    (
        "three blocks, the highest first",
        &[&[RUN_HIGH], &[RUN_MIDDLE], &[RUN_LOW]],
    ),
    (
        "three blocks, the middle one first",
        &[&[RUN_MIDDLE], &[RUN_LOW], &[RUN_HIGH]],
    ),
];

/// A delete of two or more neighbouring middle blocks is refused at commit, whether one statement
/// or several delete them and in whichever order. Each deleted block of such a run has a deleted
/// block next to it, but a stored block still stands below the run and another above it, so the
/// stored chain would have a hole. The refused transaction leaves the chain as it was.
#[tokio::test]
async fn a_delete_of_neighbouring_middle_blocks_leaves_no_hole() {
    let db = TestDb::new().await;
    store_chain(&db, CHAIN, FIRST, LONG_LAST).await;
    let stored: Vec<i64> = (FIRST..=LONG_LAST).collect();
    for (case, statements) in NEIGHBOUR_DELETES {
        let mut tx = db.worker.begin().await.unwrap();
        for numbers in statements {
            delete_blocks(&mut tx, CHAIN, numbers).await.unwrap();
        }
        assert_eq!(
            constraint(tx.commit().await),
            "block_fingerprints_no_gap",
            "{case}"
        );
        assert_eq!(stored_numbers(&db, CHAIN).await, stored, "{case}");
    }
}

/// The first rows of an empty chain from two transactions: the second waits for the first's lock
/// on the chain, then reads the first's row as the tip, so a first row of another number is
/// refused.
#[tokio::test]
async fn two_first_blocks_of_an_empty_chain_do_not_both_commit() {
    let db = TestDb::new().await;
    let mut first = db.worker.begin().await.unwrap();
    insert_fingerprint(&mut *first, CHAIN, FIRST, unique_hash(), unique_hash())
        .await
        .unwrap();
    let worker = db.worker.clone();
    let second = tokio::spawn(async move {
        let mut tx = worker.begin().await?;
        insert_fingerprint(&mut *tx, CHAIN, LAST, unique_hash(), unique_hash()).await?;
        tx.commit().await
    });
    wait_until_blocked(&db, &second).await;
    first.commit().await.unwrap();
    assert_eq!(
        constraint(second.await.unwrap()),
        "block_fingerprints_next_number"
    );
    assert_eq!(stored_numbers(&db, CHAIN).await, [FIRST]);
}

/// An insert and a delete of one chain at the same moment. An insert holds the chain's lock until
/// its transaction ends, and a delete takes it at commit, so the second reads the chain as the
/// first left it. The extension first: the delete of the old tip waits, and at commit is refused,
/// because the new block stands above it. The reorg first, which deletes the tip and stores a
/// replacement: the extension of the old tip waits, then reads the replacement as the tip, and is
/// refused.
#[tokio::test]
async fn an_insert_and_a_delete_of_one_chain_at_the_same_moment_leave_no_hole() {
    let db = TestDb::new().await;
    let hashes = store_chain(&db, CHAIN, FIRST, LAST).await;

    let mut extend = db.worker.begin().await.unwrap();
    let extension = unique_hash();
    insert_fingerprint(
        &mut *extend,
        CHAIN,
        LAST + 1,
        extension,
        hashes[hashes.len() - 1],
    )
    .await
    .unwrap();
    let worker = db.worker.clone();
    let reorg = tokio::spawn(async move {
        let mut tx = worker.begin().await?;
        delete_block(&mut tx, CHAIN, LAST).await?;
        tx.commit().await
    });
    wait_until_blocked(&db, &reorg).await;
    extend.commit().await.unwrap();
    assert_eq!(
        constraint(reorg.await.unwrap()),
        "block_fingerprints_no_gap"
    );
    assert_eq!(
        stored_numbers(&db, CHAIN).await,
        (FIRST..=LAST + 1).collect::<Vec<_>>()
    );

    let mut reorg = db.worker.begin().await.unwrap();
    delete_block(&mut reorg, CHAIN, LAST + 1).await.unwrap();
    let replacement = unique_hash();
    insert_fingerprint(
        &mut *reorg,
        CHAIN,
        LAST + 1,
        replacement,
        hashes[hashes.len() - 1],
    )
    .await
    .unwrap();
    let worker = db.worker.clone();
    let extend = tokio::spawn(async move {
        let mut tx = worker.begin().await?;
        insert_fingerprint(&mut *tx, CHAIN, LAST + 2, unique_hash(), extension).await?;
        tx.commit().await
    });
    wait_until_blocked(&db, &extend).await;
    reorg.commit().await.unwrap();
    assert_eq!(
        constraint(extend.await.unwrap()),
        "block_fingerprints_parent_hash"
    );
    let tip: (i64, Db<B256>) = sqlx::query_as(
        "SELECT number, hash FROM block_fingerprints WHERE chain_id = $1 ORDER BY number DESC LIMIT 1",
    )
    .bind(Db(CHAIN))
    .fetch_one(&db.worker)
    .await
    .unwrap();
    assert_eq!(tip, (LAST + 1, Db(replacement)));
}

/// The fingerprint checks lock a chain under a key that never equals the chain reader's lock on
/// the chain id (docs/data-model.md, "One reader per chain"), so a fingerprint write never waits
/// for the connection that holds the reader's lock.
#[tokio::test]
async fn a_fingerprint_write_never_waits_for_the_readers_chain_lock() {
    let db = TestDb::new().await;
    let reader = db.single_connection_pool(WORKER_ROLE).await;
    let held: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(Db(CHAIN))
        .fetch_one(&reader)
        .await
        .unwrap();
    assert!(held);
    let mut tx = db.worker.begin().await.unwrap();
    sqlx::query(AssertSqlSafe(format!(
        "SET LOCAL lock_timeout = '{LOCK_TIMEOUT_MS}ms'"
    )))
    .execute(&mut *tx)
    .await
    .unwrap();
    let first = unique_hash();
    insert_fingerprint(&mut *tx, CHAIN, FIRST, first, unique_hash())
        .await
        .unwrap();
    insert_fingerprint(&mut *tx, CHAIN, FIRST + 1, unique_hash(), first)
        .await
        .unwrap();
    delete_block(&mut tx, CHAIN, FIRST + 1).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(stored_numbers(&db, CHAIN).await, [FIRST]);
}

/// A transaction at REPEATABLE READ or SERIALIZABLE reads with the one snapshot it took at its
/// first statement, so after waiting for another transaction's lock on the chain it would not see
/// the blocks that transaction stored. Both fingerprint checks refuse such a transaction: an
/// insert at the statement, and a delete at commit.
#[tokio::test]
async fn a_fingerprint_write_at_one_snapshot_per_transaction_is_refused() {
    let db = TestDb::new().await;
    let hashes = store_chain(&db, CHAIN, FIRST, LAST).await;
    for level in SNAPSHOT_LEVELS {
        let mut tx = begin_at(&db.worker, level).await;
        assert_eq!(
            constraint(
                insert_fingerprint(
                    &mut *tx,
                    CHAIN,
                    LAST + 1,
                    unique_hash(),
                    hashes[hashes.len() - 1]
                )
                .await
            ),
            "block_fingerprints_read_committed",
            "insert at {level}"
        );
        let mut tx = begin_at(&db.worker, level).await;
        delete_block(&mut tx, CHAIN, LAST).await.unwrap();
        assert_eq!(
            constraint(tx.commit().await),
            "block_fingerprints_read_committed",
            "delete at {level}"
        );
    }
    assert_eq!(
        stored_numbers(&db, CHAIN).await,
        (FIRST..=LAST).collect::<Vec<_>>()
    );
}

/// Rule 24: a checkout contract row is inserted unverified and not retired, and verified_at and
/// retired_at are each set once and never cleared or changed.
#[tokio::test]
async fn a_checkout_contract_is_inserted_unused_and_each_time_is_set_once() {
    let db = TestDb::new().await;
    for (time, refused_by) in [
        (
            ContractTime::Verified,
            "checkout_contracts_inserted_unverified",
        ),
        (
            ContractTime::Retired,
            "checkout_contracts_inserted_unretired",
        ),
    ] {
        let result = sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO checkout_contracts (chain_id, address, signer, deployed_block, code_hash, {}) \
             VALUES ($1, $2, $3, 1, $4, now())",
            time.column()
        )))
        .bind(Db(ChainId::new(1)))
        .bind(Db(unique_address()))
        .bind(Db(unique_address()))
        .bind(Db(unique_hash()))
        .execute(&db.worker)
        .await;
        assert_eq!(constraint(result), refused_by);
    }
    let contract = insert_contract(&db.worker, OTHER_CHAIN, unique_address())
        .await
        .unwrap();
    for (time, refused_by) in [
        (ContractTime::Verified, "checkout_contracts_verified_once"),
        (ContractTime::Retired, "checkout_contracts_retired_once"),
    ] {
        set_contract_time(&db.worker, contract, time).await.unwrap();
        // Each statement is its own transaction, so now() is a later time.
        assert_eq!(
            constraint(set_contract_time(&db.worker, contract, time).await),
            refused_by
        );
        let cleared = sqlx::query(AssertSqlSafe(format!(
            "UPDATE checkout_contracts SET {} = NULL WHERE id = $1",
            time.column()
        )))
        .bind(contract)
        .execute(&db.worker)
        .await;
        assert_eq!(constraint(cleared), refused_by);
    }
    // Writing the same times again changes neither.
    sqlx::query(
        "UPDATE checkout_contracts SET verified_at = verified_at, retired_at = retired_at WHERE id = $1",
    )
    .bind(contract)
    .execute(&db.worker)
    .await
    .unwrap();
}

/// Rule 25: at most one contract is in use per chain, checked at commit, so a rotation can verify
/// the new row and retire the old one in either order.
#[tokio::test]
async fn a_rotation_checks_one_contract_in_use_at_commit() {
    let db = TestDb::new().await;
    let mut in_use = seed_engine(&db).await.contract_id;

    let extra = insert_contract(&db.worker, CHAIN, unique_address())
        .await
        .unwrap();
    assert_eq!(
        constraint(set_contract_time(&db.worker, extra, ContractTime::Verified).await),
        "checkout_contracts_one_in_use"
    );

    // Unverified rows, retired rows, and another chain's row in use do not count.
    insert_contract(&db.worker, CHAIN, unique_address())
        .await
        .unwrap();
    seed_engine_on(&db, OTHER_CHAIN).await;

    for retire_first in [false, true] {
        let next = insert_contract(&db.worker, CHAIN, unique_address())
            .await
            .unwrap();
        let mut tx = db.worker.begin().await.unwrap();
        let steps = if retire_first {
            [
                (in_use, ContractTime::Retired),
                (next, ContractTime::Verified),
            ]
        } else {
            [
                (next, ContractTime::Verified),
                (in_use, ContractTime::Retired),
            ]
        };
        for (contract, time) in steps {
            set_contract_time(&mut *tx, contract, time).await.unwrap();
        }
        tx.commit().await.unwrap();
        in_use = next;
    }
}
