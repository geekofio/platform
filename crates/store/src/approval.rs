//! The approval queue, charter 3.3. The gateway files a request, the steward decides it, and
//! the gateway claims the approval once, when it carries the action out.

mod digest;
mod pending;
mod render;

use std::time::Duration;

use geekofio_audit::record_context;
use geekofio_gateway::cedar_policy::{Context, EntityUid};
use sqlx::{PgPool, Postgres, Transaction};

use crate::time::interval;
use crate::{StoreError, context};
use digest::{MAX_DEPTH, Request, too_deep};
pub use pending::{Filed, Pending, pending};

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
        let context = record_context(self.context)?;
        if too_deep(&context) {
            return Err(StoreError::Depth);
        }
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
             where u.request_id operator(pg_catalog.=) r.id)
      from geekofio.approval_request r
      left join geekofio.approval_decision d on d.request_id operator(pg_catalog.=) r.id
     where r.id operator(pg_catalog.=) $1
";

const USE: &str = "
    insert into geekofio.approval_use (request_id) values ($1)
    on conflict (request_id) do nothing
";

const EXPIRED: &str = "
    select r.expires_at operator(pg_catalog.<=) pg_catalog.clock_timestamp()
      from geekofio.approval_request r
     where r.id operator(pg_catalog.=) $1
";

// A commit that returns before it is on disk can be lost, and with it the record of a use.
async fn begin(pool: &PgPool) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    sqlx::query("set local synchronous_commit = on")
        .execute(&mut *transaction)
        .await?;
    Ok(transaction)
}

/// Files a request that the steward has `wait` to decide and the gateway to claim. `wait`
/// is at most `MAX_WAIT`.
pub async fn request(
    pool: &PgPool,
    proposal: &Proposal<'_>,
    wait: Duration,
) -> Result<RequestId, StoreError> {
    if wait > MAX_WAIT {
        return Err(StoreError::Wait);
    }
    let request = proposal.to_request()?;
    let digest = request.digest();
    let mut transaction = begin(pool).await?;
    let id = sqlx::query_scalar(REQUEST)
        .bind(&request.chain)
        .bind(&request.action)
        .bind(&request.resource)
        .bind(context::encode(&request.context))
        .bind(&digest[..])
        .bind(interval(wait)?)
        .fetch_one(&mut *transaction)
        .await
        .map_err(refusal)?;
    transaction.commit().await?;
    Ok(RequestId(id))
}

// The database holds the limit on the stored text, so only it says that a context is too long.
fn refusal(error: sqlx::Error) -> StoreError {
    let constraint = error.as_database_error().and_then(|e| e.constraint());
    if constraint == Some("approval_request_context_at_most_1mib") {
        StoreError::Size
    } else {
        error.into()
    }
}

/// The steward's answer. `digest` is the one `pending` gave for what the steward was shown.
pub async fn decide(
    pool: &PgPool,
    id: RequestId,
    approved: bool,
    digest: &[u8; 32],
) -> Result<(), StoreError> {
    let mut transaction = begin(pool).await?;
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
    try_claim(pool, id, proposal)
        .await
        .unwrap_or_else(Claim::Unreadable)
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
);

async fn try_claim(
    pool: &PgPool,
    id: RequestId,
    proposal: &Proposal<'_>,
) -> Result<Claim, StoreError> {
    let wanted = proposal.to_request()?.digest();
    let mut transaction = begin(pool).await?;
    let row: Option<Row> = sqlx::query_as(LOOK_UP)
        .bind(id.0)
        .fetch_optional(&mut *transaction)
        .await?;
    let Some((chain, action, resource, context, digest, expired, approved, decided, used)) = row
    else {
        return Ok(Claim::Unknown);
    };
    if digest != wanted {
        return Ok(Claim::Unknown);
    }
    // The steward judged the stored fields, so they must be what was digested.
    if stored(chain, action, resource, &context)?.digest() != wanted {
        return Err(StoreError::Altered);
    }
    if used {
        return Ok(Claim::AlreadyUsed);
    }
    match approved {
        None if expired => return Ok(Claim::Expired),
        None => return Ok(Claim::Pending),
        Some(_) if decided.as_deref() != Some(&wanted[..]) => return Err(StoreError::Altered),
        Some(false) => return Ok(Claim::Refused),
        Some(true) if expired => return Ok(Claim::Expired),
        Some(true) => {}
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
    transaction.commit().await?;
    Ok(Claim::Approved)
}
