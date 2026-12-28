//! The audit log, charter 3.7.

mod row;

use std::time::{Duration, UNIX_EPOCH};

use geekofio_audit::{Anchor, AuditError, Entry, Head, Verifier};
use geekofio_gateway::{ActionRequest, Decision};
use sqlx::{PgExecutor, PgPool};

use crate::{StoreError, context};
use row::Row;

macro_rules! columns {
    () => {
        "sequence, time_micros, chain, action, resource, context::pg_catalog.text as context,
         outcome, reason, detail, previous_hash, hash"
    };
}

// Under a stricter level the snapshot can predate the lock, and the last entry read is stale.
const BEGIN: &str = "begin isolation level read committed";

// With `synchronous_commit` off, a crash can lose an entry that was reported as written.
const DURABLE: &str = "
    select pg_catalog.set_config('synchronous_commit', 'on', true)
     where pg_catalog.current_setting('synchronous_commit') operator(pg_catalog.=) 'off'
";

// Any role can take the lock below, so the wait for it has an end.
const PATIENCE: &str = "set local lock_timeout = '5s'";
const LOCK_NOT_AVAILABLE: &str = "55P03";

// Any number will do, as long as nothing else in the database locks it.
const LOCK: &str = "select pg_catalog.pg_advisory_xact_lock(7450479463790048372)";

const CLOCK: &str = "
    select (pg_catalog.extract('epoch', pg_catalog.clock_timestamp())
        operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8
";

const LAST: &str = concat!(
    "select ",
    columns!(),
    " from geekofio.audit_entry order by sequence desc limit 1"
);

const HEAD: &str = concat!(
    "select ",
    columns!(),
    ", (select pg_catalog.count(*) from geekofio.audit_entry) as count
       from geekofio.audit_entry order by sequence desc limit 1"
);

const ALL: &str = concat!(
    "select ",
    columns!(),
    " from geekofio.audit_entry order by sequence"
);

// Entries appended while the pages are read stay out of sight.
const BEGIN_PAGES: &str = "begin isolation level repeatable read";

// A cursor returns every row. Paging by sequence would pass over a NULL or a repeated one.
const DECLARE: &str = concat!(
    "declare geekofio_audit_pages no scroll cursor for select ",
    columns!(),
    " from geekofio.audit_entry order by sequence"
);

// The number of rows held at once.
const PAGE: &str = "fetch forward 256 from geekofio_audit_pages";

const INSERT: &str = concat!(
    "insert into geekofio.audit_entry
        (sequence, time_micros, chain, action, resource, context,
         outcome, reason, detail, previous_hash, hash)
     values ($1, $2, $3, $4, $5, $6::pg_catalog.json, $7, $8, $9, $10, $11)
     returning ",
    columns!()
);

#[derive(sqlx::FromRow)]
struct LastRow {
    #[sqlx(flatten)]
    row: Row,
    count: i64,
}

/// Writes the decision as the log's next entry, stamped by the database's clock or, if that
/// is behind, with the time of the entry before it. A clock that ran ahead leaves its time on
/// later entries until real time catches up, so `sequence`, not time, is the order.
///
/// An error means the action must not go ahead. A connection lost during the commit can leave
/// the entry in the log all the same.
#[must_use = "an action must not go ahead unless it is in the log"]
pub async fn append(
    pool: &PgPool,
    request: &ActionRequest<'_>,
    decision: &Decision,
) -> Result<Entry, StoreError> {
    write(pool, request, decision)
        .await
        .map_err(|error| match &error {
            StoreError::Database(sqlx::Error::Database(refusal))
                if refusal.code().as_deref() == Some(LOCK_NOT_AVAILABLE) =>
            {
                StoreError::Busy
            }
            _ => error,
        })
}

async fn write(
    pool: &PgPool,
    request: &ActionRequest<'_>,
    decision: &Decision,
) -> Result<Entry, StoreError> {
    let mut transaction = pool.begin_with(BEGIN).await?;
    sqlx::query(DURABLE).execute(&mut *transaction).await?;
    sqlx::query(PATIENCE).execute(&mut *transaction).await?;
    sqlx::query(LOCK).execute(&mut *transaction).await?;
    let now: i64 = sqlx::query_scalar(CLOCK)
        .fetch_one(&mut *transaction)
        .await?;
    let now = u64::try_from(now).map_err(|_| StoreError::Time)?;
    let previous = last(&mut *transaction).await?;
    let now = previous
        .as_ref()
        .map_or(now, |previous| now.max(previous.time_micros));
    let now = UNIX_EPOCH
        .checked_add(Duration::from_micros(now))
        .ok_or(StoreError::Time)?;
    let entry = Entry::record(previous.as_ref(), now, request, decision)?;

    // A row that does not read back as the entry rolls back.
    let stored = insert(&mut *transaction, &entry).await?;
    if stored != entry {
        return Err(StoreError::NotStored {
            sequence: entry.sequence,
        });
    }
    transaction.commit().await?;
    Ok(entry)
}

/// The count and last hash, to be anchored where the database's owner cannot change them.
pub async fn head(pool: &PgPool) -> Result<Head, StoreError> {
    let Some(last) = sqlx::query_as::<_, LastRow>(HEAD)
        .fetch_optional(pool)
        .await?
    else {
        return Ok(Head::of(None)?);
    };
    let sequence = last.row.sequence;
    let entry = intact(last.row.entry()?)?;
    let head = Head::of(Some(&entry))?;
    if u64::try_from(last.count) != Ok(head.count) {
        return Err(StoreError::Row {
            sequence,
            column: "sequence",
        });
    }
    Ok(head)
}

/// Checks that the stored log is the whole log `expected` names, unaltered. Entries written
/// since `expected` was taken fail the check.
pub async fn verify(pool: &PgPool, expected: &Head) -> Result<(), StoreError> {
    let entries = sqlx::query_as::<_, Row>(ALL)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(Row::entry)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(geekofio_audit::verify(&entries, expected)?)
}

/// Checks that the stored log is sound and begins with the one `anchored` names, and returns
/// its head, to be anchored next. Entries appended during the check are not part of it.
pub async fn verify_from(pool: &PgPool, anchored: &Anchor) -> Result<Head, StoreError> {
    verify_from_all(pool, std::slice::from_ref(anchored)).await
}

/// [`verify_from`] for heads taken at several times, oldest first.
pub async fn verify_from_all(pool: &PgPool, anchored: &[Anchor]) -> Result<Head, StoreError> {
    let mut verifier = Verifier::with_anchors(anchored)?;
    let mut transaction = pool.begin_with(BEGIN_PAGES).await?;
    sqlx::query(DECLARE).execute(&mut *transaction).await?;
    loop {
        let page = sqlx::query_as::<_, Row>(PAGE)
            .persistent(false)
            .fetch_all(&mut *transaction)
            .await?;
        if page.is_empty() {
            break;
        }
        for row in page {
            verifier.push(&row.entry()?)?;
        }
    }
    transaction.commit().await?;
    Ok(verifier.finish()?)
}

async fn last(executor: impl PgExecutor<'_>) -> Result<Option<Entry>, StoreError> {
    let row = sqlx::query_as::<_, Row>(LAST)
        .fetch_optional(executor)
        .await?;
    row.map(|row| intact(row.entry()?)).transpose()
}

/// Refuses to build on, or name as the head, an entry that does not match its own hash.
fn intact(entry: Entry) -> Result<Entry, StoreError> {
    if entry.computed_hash() != entry.hash {
        return Err(AuditError::AlteredEntry {
            sequence: entry.sequence,
        }
        .into());
    }
    Ok(entry)
}

async fn insert(executor: impl PgExecutor<'_>, entry: &Entry) -> Result<Entry, StoreError> {
    let unstorable = |_| StoreError::Unstorable {
        sequence: entry.sequence,
    };
    let (outcome, reason, detail) = row::outcome_columns(&entry.outcome);
    sqlx::query_as::<_, Row>(INSERT)
        .bind(i64::try_from(entry.sequence).map_err(unstorable)?)
        .bind(i64::try_from(entry.time_micros).map_err(unstorable)?)
        .bind(&entry.chain)
        .bind(&entry.action)
        .bind(&entry.resource)
        .bind(context::encode(&entry.context))
        .bind(outcome)
        .bind(reason)
        .bind(detail)
        .bind(entry.previous_hash.as_slice())
        .bind(entry.hash.as_slice())
        .fetch_one(executor)
        .await?
        .entry()
}
