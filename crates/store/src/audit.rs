//! The audit log, charter 3.7.

mod forbidden;
mod row;
mod steward;

use std::time::{Duration, UNIX_EPOCH};

use geekofio_audit::{Anchor, AuditError, Entry, Head, Outcome, Verifier};
use geekofio_gateway::{ActionRequest, Decision};
use sqlx::{PgConnection, PgPool};

use crate::{StoreError, Transaction, context, durable};
pub use forbidden::{
    Asker, Attempt, Forbidden, MAX_COUNTED, MAX_FORBIDDEN, More, NAMED_ACTION, Summary,
    forbidden_after, forbidden_by_agent, forbidden_since,
};
use row::Row;

macro_rules! columns {
    () => {
        "sequence, time_micros, chain, action, resource, context::pg_catalog.text as context,
         outcome, reason, detail, previous_hash, hash"
    };
}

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

/// Writes the decision as the log's next entry, after one for each stop, resume and retirement
/// that has none yet, stamped by the database's clock or, if that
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
    write(pool, request, &Outcome::from(decision))
        .await
        .map_err(busy)
}

/// [`append`] inside `transaction`, for any outcome. The entry is in the log once that commits.
///
/// The log's lock is held until then and everything that logs waits for it, so nothing but
/// `commit` should follow this.
#[must_use = "an action must not go ahead unless it is in the log"]
pub async fn append_in(
    transaction: &mut Transaction,
    request: &ActionRequest<'_>,
    outcome: &Outcome,
) -> Result<Entry, StoreError> {
    let doubted = transaction.doubt();
    let added = add(transaction, request, outcome).await.map_err(busy);
    transaction.settle(doubted, added.is_ok());
    added
}

fn busy(error: StoreError) -> StoreError {
    match &error {
        StoreError::Database(refusal) if durable::timed_out(refusal) => StoreError::Busy,
        _ => error,
    }
}

async fn write(
    pool: &PgPool,
    request: &ActionRequest<'_>,
    outcome: &Outcome,
) -> Result<Entry, StoreError> {
    // Any role can take the lock below, so the wait for it has an end.
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    let entry = add(&mut transaction, request, outcome).await?;
    transaction.commit().await?;
    Ok(entry)
}

async fn add(
    transaction: &mut PgConnection,
    request: &ActionRequest<'_>,
    outcome: &Outcome,
) -> Result<Entry, StoreError> {
    sqlx::query(LOCK).execute(&mut *transaction).await?;
    let now: i64 = sqlx::query_scalar(CLOCK)
        .fetch_one(&mut *transaction)
        .await?;
    let now = u64::try_from(now).map_err(|_| StoreError::Time)?;
    let mut previous = last(transaction).await?;
    let now = previous
        .as_ref()
        .map_or(now, |previous| now.max(previous.time_micros));
    let now = UNIX_EPOCH
        .checked_add(Duration::from_micros(now))
        .ok_or(StoreError::Time)?;
    for act in steward::unlogged(transaction).await? {
        let entry = act.entry(previous.as_ref(), now)?;
        store(transaction, &entry).await?;
        previous = Some(entry);
    }
    let entry = Entry::follow(previous.as_ref(), now, request, outcome)?;
    store(transaction, &entry).await?;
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
    // Entries appended while the pages are read stay out of sight.
    let mut transaction = durable::snapshot(pool).await?;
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

async fn last(transaction: &mut PgConnection) -> Result<Option<Entry>, StoreError> {
    let row = sqlx::query_as::<_, Row>(LAST)
        .fetch_optional(&mut *transaction)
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

/// A row that does not read back as the entry rolls back.
async fn store(transaction: &mut PgConnection, entry: &Entry) -> Result<(), StoreError> {
    if insert(transaction, entry).await? != *entry {
        return Err(StoreError::NotStored {
            sequence: entry.sequence,
        });
    }
    Ok(())
}

async fn insert(transaction: &mut PgConnection, entry: &Entry) -> Result<Entry, StoreError> {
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
        .fetch_one(&mut *transaction)
        .await?
        .entry()
}
