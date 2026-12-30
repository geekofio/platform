//! The caller's key for a write, so that a retry is known for what it is.

use geekofio_audit::{encode_request, record_context};
use geekofio_gateway::cedar_policy::Context;
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgArguments, PgQueryResult};
use sqlx::query::Query;
use sqlx::{PgConnection, PgPool, Postgres};

use crate::approval::RequestId;
use crate::{StoreError, Transaction, durable};

/// Why a call failed. After `Database` an action may or may not have been begun: begin it again
/// with the same key.
#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    #[error("a key is 1 to 128 ASCII letters, digits, `.`, `_`, `:` or `-`")]
    Key,
    #[error("the key already names a different request")]
    Conflict,
    #[error("no such action")]
    Unknown,
    #[error("the {0} of the action cannot be read back")]
    Unreadable(&'static str),
    #[error("another writer held the action for too long")]
    Busy,
    #[error("the database refused or could not be reached: {0}")]
    Database(#[source] sqlx::Error),
}

impl From<sqlx::Error> for ActionError {
    fn from(error: sqlx::Error) -> Self {
        if durable::timed_out(&error) {
            return Self::Busy;
        }
        Self::Database(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionId(pub i64);

/// The longest a key can be.
pub const MAX_KEY: usize = 128;

/// What a caller names one write by: 1 to [`MAX_KEY`] ASCII letters, digits, `.`, `_`, `:` or
/// `-`, which a UUID is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key(String);

impl Key {
    pub fn new(key: &str) -> Result<Self, ActionError> {
        let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte);
        if (1..=MAX_KEY).contains(&key.len()) && key.bytes().all(allowed) {
            Ok(Self(key.to_owned()))
        } else {
            Err(ActionError::Key)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Who asks for a write. Each has its own keys.
#[derive(Debug, Clone, Copy)]
pub enum Caller<'a> {
    /// The pool must hold the steward's role.
    Steward,
    /// An agent's Cedar uid. The pool must hold the gateway's role.
    Agent(&'a str),
}

impl<'a> Caller<'a> {
    fn name(self) -> &'a str {
        match self {
            Self::Steward => "steward",
            Self::Agent(uid) => uid,
        }
    }
}

/// What `begin` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Begun {
    /// The key is new, and this call recorded it.
    New(ActionId),
    /// An earlier call recorded the key for the same request.
    Seen(ActionId, State),
}

/// How far an action has got, as far as the action tables say. `Begun` says that they hold
/// nothing past its key: a steward's effect is read from the ledger, whose row names the action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Begun,
    /// It waits for the steward's answer to this request.
    Held(RequestId),
    /// It was logged as allowed and has no result, so its effect may or may not have happened.
    Allowed {
        sequence: u64,
    },
    Ended {
        ending: Ending,
        /// The log entry that says how it ended.
        sequence: u64,
        /// The stored JSON, as it was written.
        result: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    Refused,
    Done,
    Failed,
}

// Every function, operator and type is schema-qualified, so nothing planted on the search path
// stands in for one.
const BEGIN: &str = "
    insert into geekofio.action (caller, key, request_digest) values ($1, $2, $3)
    on conflict (caller, key) do nothing
    returning id
";

const FIND: &str = "
    select a.id, a.request_digest operator(pg_catalog.=) $3
      from geekofio.action a
     where a.caller operator(pg_catalog.=) $1
       and a.key operator(pg_catalog.=) $2
";

// One statement, so that the three are read as of one moment.
const STATE: &str = "
    select h.request_id, l.audit_sequence, e.outcome, e.audit_sequence,
           e.result::pg_catalog.text
      from geekofio.action a
      left join geekofio.action_held h on h.action_id operator(pg_catalog.=) a.id
      left join geekofio.action_allowed l on l.action_id operator(pg_catalog.=) a.id
      left join geekofio.action_end e on e.action_id operator(pg_catalog.=) a.id
     where a.id operator(pg_catalog.=) $1
";

type StateRow = (
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<String>,
);

/// Records that `caller` asks under `key` for the request that hashes to `digest`, or reports
/// what an earlier call under that key has come to.
pub async fn begin(
    pool: &PgPool,
    caller: Caller<'_>,
    key: &Key,
    digest: &[u8; 32],
) -> Result<Begun, ActionError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    let new: Option<i64> = sqlx::query_scalar(BEGIN)
        .bind(caller.name())
        .bind(key.as_str())
        .bind(&digest[..])
        .fetch_optional(&mut *transaction)
        .await?;
    if let Some(id) = new {
        transaction.commit().await?;
        return Ok(Begun::New(ActionId(id)));
    }
    let (id, same): (i64, bool) = sqlx::query_as(FIND)
        .bind(caller.name())
        .bind(key.as_str())
        .bind(&digest[..])
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(ActionError::Unknown)?;
    drop(transaction);
    if !same {
        return Err(ActionError::Conflict);
    }
    let id = ActionId(id);
    Ok(Begun::Seen(id, state(pool, id).await?))
}

const HELD: &str = "
    insert into geekofio.action_held (action_id, request_id) values ($1, $2)
";

const END: &str = "
    insert into geekofio.action_end (action_id, outcome, audit_sequence, result)
    values ($1, $2, $3, $4::pg_catalog.json)
";

const DIGEST_DOMAIN: &[u8] = b"geekofio.action.request.v1\0";

/// The `request_digest` of a request: SHA-256 of `encode_request`, under its own domain, with
/// no chain. `resource` is the identifier as the caller gave it, and `parameters` what else the
/// caller supplied.
pub fn digest(
    action: &str,
    resource: &str,
    parameters: &Context,
) -> Result<[u8; 32], StoreError> {
    let parameters = record_context(parameters)?;
    let bytes = encode_request(DIGEST_DOMAIN, &[], action, resource, &parameters);
    Ok(Sha256::digest(bytes).into())
}

/// Records inside `transaction` that the action waits for the steward's answer to `request`.
pub async fn held_in(
    transaction: &mut Transaction,
    id: ActionId,
    request: RequestId,
) -> Result<(), ActionError> {
    let doubted = transaction.doubt();
    let held = run(transaction, sqlx::query(HELD).bind(id.0).bind(request.0)).await;
    transaction.settle(doubted, held.is_ok());
    held?;
    Ok(())
}

/// Records inside `transaction` how the action ended, and the log entry that says so. An action
/// ends once: a second end fails. `result` is JSON, and never holds a body or a secret.
pub async fn end_in(
    transaction: &mut Transaction,
    id: ActionId,
    ending: Ending,
    sequence: u64,
    result: Option<&str>,
) -> Result<(), ActionError> {
    let doubted = transaction.doubt();
    let ended = end(transaction, id, ending, sequence, result).await;
    transaction.settle(doubted, ended.is_ok());
    ended
}

async fn run(
    transaction: &mut PgConnection,
    query: Query<'_, Postgres, PgArguments>,
) -> Result<PgQueryResult, sqlx::Error> {
    query.execute(&mut *transaction).await
}

async fn end(
    transaction: &mut PgConnection,
    id: ActionId,
    ending: Ending,
    sequence: u64,
    result: Option<&str>,
) -> Result<(), ActionError> {
    let outcome = match ending {
        Ending::Refused => "refused",
        Ending::Done => "done",
        Ending::Failed => "failed",
    };
    let sequence =
        i64::try_from(sequence).map_err(|_| ActionError::Unreadable("log entry number"))?;
    let query = sqlx::query(END)
        .bind(id.0)
        .bind(outcome)
        .bind(sequence)
        .bind(result);
    run(transaction, query).await?;
    Ok(())
}

/// What is recorded about an action. A failed read is an error, never `Begun`.
pub async fn state(pool: &PgPool, id: ActionId) -> Result<State, ActionError> {
    let (request, allowed, outcome, ended, result): StateRow = sqlx::query_as(STATE)
        .bind(id.0)
        .fetch_optional(pool)
        .await?
        .ok_or(ActionError::Unknown)?;
    let sequence = |stored: i64| {
        u64::try_from(stored).map_err(|_| ActionError::Unreadable("log entry number"))
    };
    if let (Some(outcome), Some(ended)) = (outcome, ended) {
        let ending = match outcome.as_str() {
            "refused" => Ending::Refused,
            "done" => Ending::Done,
            "failed" => Ending::Failed,
            _ => return Err(ActionError::Unreadable("outcome")),
        };
        return Ok(State::Ended {
            ending,
            sequence: sequence(ended)?,
            result,
        });
    }
    if let Some(allowed) = allowed {
        return Ok(State::Allowed {
            sequence: sequence(allowed)?,
        });
    }
    Ok(request.map_or(State::Begun, |request| State::Held(RequestId(request))))
}
