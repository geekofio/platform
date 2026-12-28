//! The approval queue, charter 3.3. The gateway files a request, the steward decides it, and
//! the gateway claims the approval once, when it carries the action out.

mod digest;

use std::time::{Duration, SystemTime};

use geekofio_gateway::cedar_policy::{Context, EntityUid};
use sqlx::PgPool;

use crate::StoreError;
use crate::time::{from_micros, interval};
use digest::Rendered;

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
    fn render(&self) -> Result<Rendered, StoreError> {
        Ok(Rendered {
            chain: self.chain.iter().map(ToString::to_string).collect(),
            action: self.action.to_string(),
            resource: self.resource.to_string(),
            context: digest::context_value(self.context)?,
        })
    }
}

/// The longest a request can wait, 30 days.
pub const MAX_WAIT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestId(pub i64);

/// A request waiting for the steward.
#[derive(Debug)]
pub struct Pending {
    pub id: RequestId,
    pub requested_at: SystemTime,
    pub expires_at: SystemTime,
    pub chain: Vec<String>,
    pub action: String,
    pub resource: String,
    /// The context as JSON.
    pub context: String,
    /// What to hand back to `decide`.
    pub digest: [u8; 32],
}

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
    values ($1, $2, $3, $4::pg_catalog.jsonb, $5, pg_catalog.now() operator(pg_catalog.+) $6)
    returning id
";

const DECIDE: &str = "
    insert into geekofio.approval_decision (request_id, approved, digest) values ($1, $2, $3)
";

const PENDING: &str = "
    select
        r.id,
        (pg_catalog.extract('epoch', r.requested_at)
            operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
        (pg_catalog.extract('epoch', r.expires_at)
            operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
        r.chain, r.action, r.resource, r.context::pg_catalog.text, r.digest
      from geekofio.approval_request r
     where r.expires_at operator(pg_catalog.>) pg_catalog.clock_timestamp()
       and not exists (
           select from geekofio.approval_decision d
            where d.request_id operator(pg_catalog.=) r.id)
     order by r.id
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
    let request = proposal.render()?;
    let digest = request.digest();
    let id = sqlx::query_scalar(REQUEST)
        .bind(&request.chain)
        .bind(&request.action)
        .bind(&request.resource)
        .bind(request.context.to_string())
        .bind(&digest[..])
        .bind(interval(wait)?)
        .fetch_one(pool)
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
    sqlx::query(DECIDE)
        .bind(id.0)
        .bind(approved)
        .bind(&digest[..])
        .execute(pool)
        .await?;
    Ok(())
}

type PendingRow = (i64, i64, i64, Vec<String>, String, String, String, Vec<u8>);

/// The requests that are undecided and not expired, oldest first.
pub async fn pending(pool: &PgPool) -> Result<Vec<Pending>, StoreError> {
    let rows: Vec<PendingRow> = sqlx::query_as(PENDING).fetch_all(pool).await?;
    rows.into_iter()
        .map(
            |(id, requested_at, expires_at, chain, action, resource, context, digest)| {
                Ok(Pending {
                    id: RequestId(id),
                    requested_at: from_micros(requested_at).ok_or(StoreError::Time)?,
                    expires_at: from_micros(expires_at).ok_or(StoreError::Time)?,
                    chain,
                    action,
                    resource,
                    context,
                    digest: digest.try_into().map_err(|_| StoreError::Altered)?,
                })
            },
        )
        .collect()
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
    let wanted = proposal.render()?.digest();
    let mut transaction = pool.begin().await?;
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
    let stored = Rendered {
        chain,
        action,
        resource,
        context: serde_json::from_str(&context).map_err(|_| StoreError::Altered)?,
    };
    if stored.digest() != wanted {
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
