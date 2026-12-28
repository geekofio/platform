#[path = "../../../gateway/tests/common/mod.rs"]
pub mod case;

use std::time::Duration;

use case::Case;
use geekofio_audit::{Entry, Head};
use geekofio_gateway::{ActionRequest, Decision};
use geekofio_store::{StoreError, audit};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

pub const AS_GATEWAY: &str = "set role geekofio_gateway";
pub const AS_STEWARD: &str = "set role geekofio_steward";

pub fn request(case: &Case) -> ActionRequest<'_> {
    ActionRequest {
        chain: &case.chain,
        action: &case.action,
        resource: &case.resource,
        context: &case.context,
        entities: &case.entities,
        now: case.now,
        lease_expires_at: case.lease_expires_at,
    }
}

pub async fn try_append(pool: &PgPool) -> Result<Entry, StoreError> {
    let case = Case::new(&["a"]);
    audit::append(pool, &request(&case), &Decision::Allow).await
}

pub async fn append(pool: &PgPool) -> Entry {
    try_append(pool).await.unwrap()
}

/// The stored log verifies against its own head, which is returned.
pub async fn assert_sound(pool: &PgPool) -> Head {
    let head = audit::head(pool).await.unwrap();
    audit::verify(pool, &head).await.unwrap();
    head
}

pub async fn count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.audit_entry")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// An `allow` row with these links, as a writer that bypasses the Rust would send it.
pub async fn raw_insert(
    pool: impl sqlx::PgExecutor<'_>,
    sequence: i64,
    previous_hash: &[u8],
    hash: &[u8],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into geekofio.audit_entry
            (sequence, time_micros, chain, action, resource, context, outcome,
             previous_hash, hash)
         values ($1, 1, '{}', 'a', 'r', '[[null,\"record\",0]]', 'allow', $2, $3)",
    )
    .bind(sequence)
    .bind(previous_hash)
    .bind(hash)
    .execute(pool)
    .await?;
    Ok(())
}

/// What a forger who recomputes every hash from `from` on leaves behind.
pub async fn rehash(pool: &PgPool, forged: &mut [Entry], from: usize, keep: Option<&str>) {
    for index in from..forged.len() {
        let previous = forged[index - 1].hash;
        let entry = &mut forged[index];
        let altered = index == from;
        if !(altered && keep == Some("previous_hash")) {
            entry.previous_hash = previous;
        }
        if !(altered && keep == Some("hash")) {
            entry.hash = entry.computed_hash();
        }
        let done = sqlx::query(
            "update geekofio.audit_entry set previous_hash = $1, hash = $2 where sequence = $3",
        )
        .bind(entry.previous_hash.as_slice())
        .bind(entry.hash.as_slice())
        .bind(i64::try_from(entry.sequence).unwrap())
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(done.rows_affected(), 1);
    }
}

/// Several connections to the test's database, each running `setup` first.
pub async fn sessions(pool: &PgPool, size: u32, setup: &'static str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(size)
        .acquire_timeout(Duration::from_secs(60))
        .after_connect(move |connection, _| {
            Box::pin(async move {
                sqlx::raw_sql(setup).execute(connection).await?;
                Ok(())
            })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap()
}

pub fn database_code<T: std::fmt::Debug>(result: &Result<T, StoreError>) -> String {
    match result {
        Err(StoreError::Database(error)) => super::code(error).unwrap(),
        other => panic!("not a database error: {other:?}"),
    }
}
