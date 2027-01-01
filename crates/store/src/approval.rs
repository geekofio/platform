//! The approval queue, charter 3.3. The gateway files a request, the steward decides it, and
//! the gateway claims the approval once, when it carries the action out.

mod digest;
mod pending;
mod render;

use std::time::Duration;

use geekofio_audit::{ContextValue, record_context};
use geekofio_gateway::cedar_policy::{Context, EntityUid};
use geekofio_gateway::{DenyReason, check_context};
use sqlx::{PgConnection, PgPool};

use crate::time::interval;
use crate::{StoreError, Transaction, context, durable};
use digest::{MAX_DEPTH, Request};
pub use pending::{Filed, Pending, pending};

/// The context attributes that carry money, in millionths of a US dollar. The service writes
/// them and whoever shows a request reads them.
pub const AMOUNT_MICROS: &str = "amountMicros";
pub const BUDGET_MICROS: &str = "budgetMicros";
/// The subordinate's monthly allowance once the request is carried out.
pub const ALLOWANCE_AFTER_MICROS: &str = "allowanceAfterMicros";

/// An action that needs a human decision.
#[derive(Debug, Clone, Copy)]
pub struct Proposal<'a> {
    /// Ordered from the root agent to the acting agent.
    pub chain: &'a [EntityUid],
    pub action: &'a EntityUid,
    pub resource: &'a EntityUid,
    pub context: &'a Context,
}

impl Proposal<'_> {
    fn to_request(self) -> Result<Request, StoreError> {
        // Ahead of anything that recurses over the context.
        check_context(self.context).map_err(|reason| match *reason {
            DenyReason::ContextTooDeep { .. } => StoreError::Depth,
            DenyReason::ContextTooLarge { .. } => StoreError::Size,
            _ => StoreError::Context(reason),
        })?;
        let context = record_context(self.context)?;
        Ok(Request {
            chain: self.chain.iter().map(ToString::to_string).collect(),
            action: self.action.to_string(),
            resource: self.resource.to_string(),
            context,
        })
    }
}

/// The longest a request can wait, 30 days.
pub const MAX_WAIT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestId(pub i64);

/// Whether the gateway may carry out a request. Only `Approved` says it may.
#[derive(Debug)]
#[must_use]
pub enum Claim {
    /// The approval is now used up.
    Approved,
    Pending,
    Refused,
    Expired,
    AlreadyUsed,
    /// A stop came after the request was filed, so it has to be asked for again.
    Ended,
    /// No request with this id is for this action.
    Unknown,
    Unreadable(StoreError),
}

// Every function, operator and type is schema-qualified, so nothing planted on the search path
// stands in for one.
const REQUEST: &str = "
    insert into geekofio.approval_request (chain, action, resource, context, digest, expires_at)
    values ($1, $2, $3, $4::pg_catalog.json, $5, pg_catalog.now() operator(pg_catalog.+) $6)
    returning id
";

const DECIDE: &str = "
    insert into geekofio.approval_decision (request_id, approved, digest) values ($1, $2, $3)
";

const STORED: &str = "
    select r.chain, r.action, r.resource, r.context::pg_catalog.text, r.digest
      from geekofio.approval_request r
     where r.id operator(pg_catalog.=) $1
";

const LOOK_UP: &str = "
    select
        r.chain, r.action, r.resource, r.context::pg_catalog.text, r.digest,
        r.expires_at operator(pg_catalog.<=) pg_catalog.clock_timestamp(),
        d.approved, d.digest,
        exists (
            select from geekofio.approval_use u
             where u.request_id operator(pg_catalog.=) r.id),
        exists (
            select from geekofio.steward_stop s
             where s.id operator(pg_catalog.>) coalesce(r.after_stop_id, 0))
      from geekofio.approval_request r
      left join geekofio.approval_decision d on d.request_id operator(pg_catalog.=) r.id
     where r.id operator(pg_catalog.=) $1
";

const USE: &str = "
    insert into geekofio.approval_use (request_id) values ($1)
    on conflict (request_id) do nothing
";

const CONTEXT: &str = "
    select r.context::pg_catalog.text
      from geekofio.approval_request r
     where r.id operator(pg_catalog.=) $1
";

const EXPIRED: &str = "
    select r.expires_at operator(pg_catalog.<=) pg_catalog.clock_timestamp()
      from geekofio.approval_request r
     where r.id operator(pg_catalog.=) $1
";

// Longer than the default. A claim that waits on another claim of its request, and whose
// request expires meanwhile, is told that it expired.
const PATIENCE: Duration = Duration::from_secs(15);

/// Names what the database turned a write down for.
fn refusal(error: StoreError) -> StoreError {
    let StoreError::Database(database) = &error else {
        return error;
    };
    if durable::timed_out(database) {
        return StoreError::ApprovalBusy;
    }
    match database.as_database_error().and_then(|e| e.constraint()) {
        Some("approval_request_while_stopped") => StoreError::Stopped,
        Some("approval_decision_before_stop" | "approval_use_before_stop") => {
            StoreError::ApprovalEnded
        }
        _ => error,
    }
}

/// What a claim that failed says.
fn failed(error: StoreError) -> Claim {
    match refusal(error) {
        StoreError::ApprovalEnded => Claim::Ended,
        error => Claim::Unreadable(error),
    }
}

/// Files a request that the steward has `wait` to decide and the gateway to claim. `wait`
/// is at most `MAX_WAIT`. It is refused while the system is stopped, and the next stop ends
/// it.
pub async fn request(
    pool: &PgPool,
    proposal: &Proposal<'_>,
    wait: Duration,
) -> Result<RequestId, StoreError> {
    if wait > MAX_WAIT {
        return Err(StoreError::Wait);
    }
    let request = proposal.to_request()?;
    file(pool, &request, wait).await.map_err(refusal)
}

/// A [`Transaction`] for [`request_in`] that waits for a lock as long as [`request`] does. It
/// must not append to the log, whose writers it would hold up with no bound on the whole.
pub async fn filing(pool: &PgPool) -> Result<Transaction, StoreError> {
    durable::patient(pool, PATIENCE).await
}

/// [`request`] inside `transaction`.
pub async fn request_in(
    transaction: &mut Transaction,
    proposal: &Proposal<'_>,
    wait: Duration,
) -> Result<RequestId, StoreError> {
    let doubted = transaction.doubt();
    let filed = if wait > MAX_WAIT {
        Err(StoreError::Wait)
    } else {
        match proposal.to_request() {
            Ok(request) => insert(transaction, &request, wait).await.map_err(refusal),
            Err(error) => Err(error),
        }
    };
    transaction.settle(doubted, filed.is_ok());
    filed
}

async fn file(pool: &PgPool, request: &Request, wait: Duration) -> Result<RequestId, StoreError> {
    let mut transaction = durable::begin_bounded(pool, PATIENCE).await?;
    let id = insert(&mut transaction, request, wait).await?;
    transaction.commit().await?;
    Ok(id)
}

async fn insert(
    transaction: &mut PgConnection,
    request: &Request,
    wait: Duration,
) -> Result<RequestId, StoreError> {
    let digest = request.digest();
    let id = sqlx::query_scalar(REQUEST)
        .bind(&request.chain)
        .bind(&request.action)
        .bind(&request.resource)
        .bind(context::encode(&request.context))
        .bind(&digest[..])
        .bind(interval(wait)?)
        .fetch_one(&mut *transaction)
        .await?;
    Ok(RequestId(id))
}

/// The steward's answer. `digest` is the one `pending` gave for what the steward was shown.
pub async fn decide(
    pool: &PgPool,
    id: RequestId,
    approved: bool,
    digest: &[u8; 32],
) -> Result<(), StoreError> {
    record(pool, id, approved, digest).await.map_err(refusal)
}

async fn record(
    pool: &PgPool,
    id: RequestId,
    approved: bool,
    digest: &[u8; 32],
) -> Result<(), StoreError> {
    let mut transaction = durable::begin_bounded(pool, PATIENCE).await?;
    let row: Option<StoredRow> = sqlx::query_as(STORED)
        .bind(id.0)
        .fetch_optional(&mut *transaction)
        .await?;
    // With no row, the insert is what refuses.
    if let Some((chain, action, resource, context, filed)) = row
        && stored(chain, action, resource, &context)?.digest()[..] != filed[..]
    {
        return Err(StoreError::Altered);
    }
    sqlx::query(DECIDE)
        .bind(id.0)
        .bind(approved)
        .bind(&digest[..])
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(())
}

type StoredRow = (Vec<String>, String, String, String, Vec<u8>);

fn stored(
    chain: Vec<String>,
    action: String,
    resource: String,
    context: &str,
) -> Result<Request, StoreError> {
    Ok(Request {
        chain,
        action,
        resource,
        context: context::decode(context, MAX_DEPTH + 1).ok_or(StoreError::Altered)?,
    })
}

/// Uses up the approval of request `id`, if it has one for exactly this proposal. Call it
/// before carrying the action out.
pub async fn claim(pool: &PgPool, id: RequestId, proposal: &Proposal<'_>) -> Claim {
    try_claim(pool, id, proposal).await.unwrap_or_else(failed)
}

type Row = (
    Vec<String>,
    String,
    String,
    String,
    Vec<u8>,
    bool,
    Option<bool>,
    Option<Vec<u8>>,
    bool,
    bool,
);

/// [`claim`] inside `transaction`, where the approval is used up only once that commits, so
/// nothing may be carried out outside the database before then. Any answer but `Approved`
/// spoils the transaction. It waits for a lock no longer than the transaction's other writes.
///
/// Effects written in the same transaction rest on the database's check at commit alone to
/// stay behind a stop. `set constraints all immediate` moves that check ahead of the commit,
/// and a stop can commit between the two. Before treating the claim as good, compare the
/// request's `after_stop_id` with the latest stop.
pub async fn claim_in(
    transaction: &mut Transaction,
    id: RequestId,
    proposal: &Proposal<'_>,
) -> Claim {
    let doubted = transaction.doubt();
    let claim = match proposal.to_request() {
        Ok(request) => use_up(transaction, id, request.digest()).await,
        Err(error) => Err(error),
    };
    let claim = claim.unwrap_or_else(failed);
    transaction.settle(doubted, matches!(claim, Claim::Approved));
    claim
}

async fn try_claim(
    pool: &PgPool,
    id: RequestId,
    proposal: &Proposal<'_>,
) -> Result<Claim, StoreError> {
    let wanted = proposal.to_request()?.digest();
    let mut transaction = durable::begin_bounded(pool, PATIENCE).await?;
    let claim = use_up(&mut transaction, id, wanted).await?;
    if matches!(claim, Claim::Approved) {
        transaction.commit().await?;
    }
    Ok(claim)
}

/// How far a request has got. Only a claim says that one may be carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Pending,
    /// Approved, unused, unexpired and not ended by a stop.
    Approved,
    Refused,
    Expired,
    Used,
    Ended,
}

impl Standing {
    fn of(used: bool, approved: Option<bool>, expired: bool, ended: bool) -> Self {
        match approved {
            _ if used => Self::Used,
            Some(false) => Self::Refused,
            _ if expired => Self::Expired,
            _ if ended => Self::Ended,
            None => Self::Pending,
            Some(true) => Self::Approved,
        }
    }
}

/// The boolean that request `id` was filed with under `name`, or nothing if there is no such
/// request or it holds none.
pub async fn filed_flag(
    pool: &PgPool,
    id: RequestId,
    name: &str,
) -> Result<Option<bool>, StoreError> {
    let filed: Option<String> = sqlx::query_scalar(CONTEXT)
        .bind(id.0)
        .fetch_optional(pool)
        .await?;
    let Some(filed) = filed else {
        return Ok(None);
    };
    let context = context::decode(&filed, MAX_DEPTH + 1).ok_or(StoreError::Altered)?;
    Ok(match context.get(name) {
        Some(ContextValue::Bool(flag)) => Some(*flag),
        _ => None,
    })
}

/// The whole number that request `id` was filed with under `name`, or nothing if there is no
/// such request or it holds none.
pub async fn filed_number(
    pool: &PgPool,
    id: RequestId,
    name: &str,
) -> Result<Option<i64>, StoreError> {
    let filed: Option<String> = sqlx::query_scalar(CONTEXT)
        .bind(id.0)
        .fetch_optional(pool)
        .await?;
    let Some(filed) = filed else {
        return Ok(None);
    };
    let context = context::decode(&filed, MAX_DEPTH + 1).ok_or(StoreError::Altered)?;
    Ok(match context.get(name) {
        Some(ContextValue::Long(number)) => Some(*number),
        _ => None,
    })
}

/// Where request `id` stands, without using anything up. A request that does not exist is an
/// error.
pub async fn standing(pool: &PgPool, id: RequestId) -> Result<Standing, StoreError> {
    let row: Row = sqlx::query_as(LOOK_UP).bind(id.0).fetch_one(pool).await?;
    let (.., expired, approved, _, used, ended) = row;
    Ok(Standing::of(used, approved, expired, ended))
}

async fn use_up(
    transaction: &mut PgConnection,
    id: RequestId,
    wanted: [u8; 32],
) -> Result<Claim, StoreError> {
    let row: Option<Row> = sqlx::query_as(LOOK_UP)
        .bind(id.0)
        .fetch_optional(&mut *transaction)
        .await?;
    let Some(row) = row else {
        return Ok(Claim::Unknown);
    };
    let (chain, action, resource, context, digest, expired, approved, decided, used, ended) = row;
    if digest != wanted {
        return Ok(Claim::Unknown);
    }
    // The steward judged the stored fields, so they must be what was digested.
    if stored(chain, action, resource, &context)?.digest() != wanted {
        return Err(StoreError::Altered);
    }
    if !used && approved.is_some() && decided.as_deref() != Some(&wanted[..]) {
        return Err(StoreError::Altered);
    }
    match Standing::of(used, approved, expired, ended) {
        Standing::Used => return Ok(Claim::AlreadyUsed),
        Standing::Refused => return Ok(Claim::Refused),
        Standing::Expired => return Ok(Claim::Expired),
        Standing::Ended => return Ok(Claim::Ended),
        Standing::Pending => return Ok(Claim::Pending),
        Standing::Approved => {}
    }
    let inserted = sqlx::query(USE)
        .bind(id.0)
        .execute(&mut *transaction)
        .await?;
    if inserted.rows_affected() != 1 {
        return Ok(Claim::AlreadyUsed);
    }
    // The insert may have waited on another claim's row.
    let expired: bool = sqlx::query_scalar(EXPIRED)
        .bind(id.0)
        .fetch_one(&mut *transaction)
        .await?;
    if expired {
        return Ok(Claim::Expired);
    }
    Ok(Claim::Approved)
}
