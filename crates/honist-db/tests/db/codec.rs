//! `Db` writes and reads each domain type in the form Postgres itself reads and prints, checked
//! against Postgres's own text form of the value.

use alloy_primitives::{Address, B256, U256};
use honist_checkout::{Amount, ChainId, Deadline, OrderId, TokenAddress, WalletAddress};
use honist_db::Db;
use sqlx::{PgPool, Row};

use crate::support::TestDb;

/// Postgres's text for the value `Db` wrote, and the value `Db` reads back.
async fn through_postgres<T>(pool: &PgPool, value: T, sql_type: &str) -> (String, Db<T>)
where
    Db<T>: for<'q> sqlx::Encode<'q, sqlx::Postgres>
        + for<'r> sqlx::Decode<'r, sqlx::Postgres>
        + sqlx::Type<sqlx::Postgres>
        + Send
        + Unpin,
    T: Clone + Send,
{
    let text: String =
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT $1::{sql_type}::text")))
            .bind(Db(value.clone()))
            .fetch_one(pool)
            .await
            .unwrap();
    let read: Db<T> =
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT $1::text::{sql_type}")))
            .bind(&text)
            .fetch_one(pool)
            .await
            .unwrap();
    (text, read)
}

/// Reads the one value `sql` returns, in Postgres's binary format, as a prepared statement does.
async fn read<T>(pool: &PgPool, sql: &'static str) -> Result<Db<T>, sqlx::Error>
where
    Db<T>: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres> + Send + Unpin,
{
    sqlx::query_scalar(sql).fetch_one(pool).await
}

/// Reads the one value `sql` returns in Postgres's text format, as the simple query protocol
/// sends every value.
async fn read_text<T>(pool: &PgPool, sql: &'static str) -> Result<Db<T>, sqlx::Error>
where
    Db<T>: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    sqlx::raw_sql(sql).fetch_one(pool).await?.try_get(0)
}

fn ten_pow(exponent: u64) -> U256 {
    U256::from(10).pow(U256::from(exponent))
}

#[tokio::test]
async fn uint256_values_match_postgres_numeric() {
    let db = TestDb::new().await;
    let base = U256::from(10_000);
    let values = [
        U256::ZERO,
        U256::from(1),
        U256::from(9_999),
        base,
        base + U256::from(1),
        base * base,
        U256::from(i64::MAX.unsigned_abs()),
        U256::from(i64::MAX.unsigned_abs()) + U256::from(1),
        ten_pow(76),
        ten_pow(77),
        U256::from(1) << 255,
        U256::MAX - U256::from(1),
        U256::MAX,
    ];
    for value in values {
        let (text, back) = through_postgres(&db.worker, value, "numeric").await;
        assert_eq!(text, value.to_string());
        assert_eq!(back, Db(value));
    }
}

/// Values that are no uint256: below zero, with a fraction, not a number, or above 2^256 - 1.
const NOT_UINT256: [&str; 7] = [
    "SELECT '-1'::numeric",
    "SELECT '1.5'::numeric",
    "SELECT '0.0001'::numeric",
    "SELECT 'NaN'::numeric",
    "SELECT 'Infinity'::numeric",
    "SELECT '-Infinity'::numeric",
    "SELECT '115792089237316195423570985008687907853269984665640564039457584007913129639936'::numeric",
];

#[tokio::test]
async fn numeric_values_outside_uint256_are_refused_in_binary_and_in_text() {
    let db = TestDb::new().await;
    for sql in NOT_UINT256 {
        let binary = read::<U256>(&db.worker, sql).await;
        assert!(
            matches!(binary, Err(sqlx::Error::ColumnDecode { .. })),
            "{sql}: {binary:?}"
        );
        let text = read_text::<U256>(&db.worker, sql).await;
        assert!(
            matches!(text, Err(sqlx::Error::ColumnDecode { .. })),
            "{sql}: {text:?}"
        );
    }
    // A whole number written with a fraction of zeros is still whole, in both formats.
    for sql in ["SELECT '20000.000'::numeric", "SELECT 20000::numeric"] {
        let expected = Db(U256::from(20_000));
        assert_eq!(read::<U256>(&db.worker, sql).await.unwrap(), expected);
        assert_eq!(read_text::<U256>(&db.worker, sql).await.unwrap(), expected);
    }
    assert_eq!(
        read_text::<U256>(
            &db.worker,
            "SELECT '115792089237316195423570985008687907853269984665640564039457584007913129639935'::numeric"
        )
        .await
        .unwrap(),
        Db(U256::MAX)
    );
}

#[tokio::test]
async fn a_zero_amount_is_not_read_as_an_amount() {
    let db = TestDb::new().await;
    let result = read::<Amount>(&db.worker, "SELECT 0::numeric").await;
    assert!(
        matches!(result, Err(sqlx::Error::ColumnDecode { .. })),
        "{result:?}"
    );
    let one = read::<Amount>(&db.worker, "SELECT 1::numeric")
        .await
        .unwrap();
    assert_eq!(one.0.get(), U256::from(1));
}

/// A value of another column type is refused, not read through the wrong format: the eight bytes
/// of the bigint 1 would read as the numeric 0.
#[tokio::test]
async fn a_column_of_another_type_is_refused() {
    let db = TestDb::new().await;
    for result in [
        read::<U256>(&db.worker, "SELECT 1::bigint")
            .await
            .map(|_| ()),
        read::<Deadline>(&db.worker, "SELECT 1::bigint")
            .await
            .map(|_| ()),
        read::<ChainId>(&db.worker, "SELECT 1::numeric")
            .await
            .map(|_| ()),
        read::<Address>(&db.worker, "SELECT 'x'::text")
            .await
            .map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(sqlx::Error::ColumnDecode { .. })),
            "{result:?}"
        );
    }
}

#[tokio::test]
async fn ids_addresses_and_hashes_round_trip() {
    let db = TestDb::new().await;
    let order = OrderId::new_v7();
    let (text, back) = through_postgres(&db.worker, order, "uuid").await;
    assert_eq!(text, order.as_uuid().to_string());
    assert_eq!(back, Db(order));

    // Bytes 0x01 to 0x14 in order, so a reversed or rotated write shows in the text.
    let address = Address::from(std::array::from_fn::<u8, 20, _>(|i| {
        u8::try_from(i + 1).unwrap()
    }));
    let (text, back) = through_postgres(&db.worker, address, "bytea").await;
    assert_eq!(text, "\\x0102030405060708090a0b0c0d0e0f1011121314");
    assert_eq!(back, Db(address));

    let wallet = WalletAddress::new(address).unwrap();
    assert_eq!(
        through_postgres(&db.worker, wallet, "bytea").await,
        (text.clone(), Db(wallet))
    );
    let token = TokenAddress::new(address).unwrap();
    assert_eq!(
        through_postgres(&db.worker, token, "bytea").await,
        (text, Db(token))
    );

    let hash = B256::from(std::array::from_fn::<u8, 32, _>(|i| {
        u8::try_from(i + 1).unwrap()
    }));
    let (text, back) = through_postgres(&db.worker, hash, "bytea").await;
    assert_eq!(
        text,
        "\\x0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20"
    );
    assert_eq!(back, Db(hash));
}

#[tokio::test]
async fn bytes_of_the_wrong_length_or_a_zero_wallet_are_refused() {
    let db = TestDb::new().await;
    let nineteen = "SELECT '\\x00000000000000000000000000000000000001'::bytea";
    assert!(matches!(
        read::<Address>(&db.worker, nineteen).await,
        Err(sqlx::Error::ColumnDecode { .. })
    ));
    assert!(matches!(
        read::<B256>(&db.worker, "SELECT '\\x01'::bytea").await,
        Err(sqlx::Error::ColumnDecode { .. })
    ));
    let zero = "SELECT '\\x0000000000000000000000000000000000000000'::bytea";
    assert!(matches!(
        read::<WalletAddress>(&db.worker, zero).await,
        Err(sqlx::Error::ColumnDecode { .. })
    ));
    assert!(matches!(
        read::<TokenAddress>(&db.worker, zero).await,
        Err(sqlx::Error::ColumnDecode { .. })
    ));
    assert_eq!(
        read::<Address>(&db.worker, zero).await.unwrap(),
        Db(Address::ZERO)
    );
}

/// A deadline is any uint64, so it is stored as a numeric of the uint64 domain.
#[tokio::test]
async fn every_uint64_deadline_round_trips() {
    let db = TestDb::new().await;
    let above_i64 = i64::MAX.unsigned_abs() + 1;
    for seconds in [0, 1, i64::MAX.unsigned_abs(), above_i64, u64::MAX] {
        let deadline = Deadline::from_unix_seconds(seconds);
        let (text, back) = through_postgres(&db.worker, deadline, "uint64").await;
        assert_eq!(text, seconds.to_string());
        assert_eq!(back, Db(deadline));
    }
    for sql in [
        "SELECT 18446744073709551616::numeric",
        "SELECT -1::numeric",
        "SELECT 1.5::numeric",
    ] {
        let result = read::<Deadline>(&db.worker, sql).await;
        assert!(
            matches!(result, Err(sqlx::Error::ColumnDecode { .. })),
            "{sql}: {result:?}"
        );
    }
}

/// A chain id is a bigint. One above i64::MAX is refused on write and one below zero on read,
/// rather than wrapping to the other sign.
#[tokio::test]
async fn chain_ids_are_bigint_and_never_wrap() {
    let db = TestDb::new().await;
    for id in [0, 84_532, i64::MAX.unsigned_abs()] {
        let chain = ChainId::new(id);
        let (text, back) = through_postgres(&db.worker, chain, "bigint").await;
        assert_eq!(text, id.to_string());
        assert_eq!(back, Db(chain));
    }
    let too_large = sqlx::query("SELECT $1")
        .bind(Db(ChainId::new(i64::MAX.unsigned_abs() + 1)))
        .execute(&db.worker)
        .await;
    assert!(
        matches!(too_large, Err(sqlx::Error::Encode(_))),
        "{too_large:?}"
    );
    let negative = read::<ChainId>(&db.worker, "SELECT -1::bigint").await;
    assert!(
        matches!(negative, Err(sqlx::Error::ColumnDecode { .. })),
        "{negative:?}"
    );
}
