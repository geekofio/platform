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
    #[error("the action is held, so only its resumption ends it")]
    Held,
    #[error("the action is not held")]
    NotHeld,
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

const IS_HELD: &str = "
    select exists (
        select from geekofio.action_held h where h.action_id operator(pg_catalog.=) $1)
";

// The holder sits idle while the call runs, and a server's own timeouts must not end it.
const UNBOUNDED: &str = "
    select pg_catalog.set_config('idle_in_transaction_session_timeout', '0', true),
           pg_catalog.set_config('transaction_timeout', '0', true)
";

const ENTER: &str = "
    select pg_catalog.pg_try_advisory_xact_lock($1)
";

const ALIVE: &str = "select true";

const LOCK_DOMAIN: &[u8] = b"geekofio.action.lock.v1\0";

/// The advisory lock that stands for one caller's key. It is taken from SHA-256, not from a
/// hash of PostgreSQL's, so that no caller can choose a key that lands on another lock of the
/// gateway's, such as the audit log's.
fn lock_id(caller: &str, key: &str) -> i64 {
    let mut hash = Sha256::new();
    hash.update(LOCK_DOMAIN);
    // Each leads with its length, so that no two pairs make one text.
    for part in [caller, key] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    let mut first = [0; 8];
    for (to, from) in first.iter_mut().zip(hash.finalize()) {
        *to = from;
    }
    i64::from_be_bytes(first)
}

const DIGEST_DOMAIN: &[u8] = b"geekofio.action.request.v1\0";

/// The `request_digest` of a request: SHA-256 of `encode_request`, under its own domain, with
/// no chain. `resource` is the identifier as the caller gave it, and `parameters` what else the
/// caller supplied.
pub fn digest(action: &str, resource: &str, parameters: &Context) -> Result<[u8; 32], StoreError> {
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
///
/// A held action is refused here, so that nothing but its resumption, by [`end_held_in`], can
/// end it while its request waits.
pub async fn end_in(
    transaction: &mut Transaction,
    id: ActionId,
    ending: Ending,
    sequence: u64,
    result: Option<&str>,
) -> Result<(), ActionError> {
    let doubted = transaction.doubt();
    let ended = end_as(transaction, false, id, ending, sequence, result).await;
    transaction.settle(doubted, ended.is_ok());
    ended
}

/// [`end_in`] for a held action, and no other.
pub async fn end_held_in(
    transaction: &mut Transaction,
    id: ActionId,
    ending: Ending,
    sequence: u64,
    result: Option<&str>,
) -> Result<(), ActionError> {
    let doubted = transaction.doubt();
    let ended = end_as(transaction, true, id, ending, sequence, result).await;
    transaction.settle(doubted, ended.is_ok());
    ended
}

/// Ends the action and then looks at whether it is held. The insert takes the action's row, as
/// holding it does, so the look that follows misses no holder.
async fn end_as(
    transaction: &mut PgConnection,
    held: bool,
    id: ActionId,
    ending: Ending,
    sequence: u64,
    result: Option<&str>,
) -> Result<(), ActionError> {
    end(transaction, id, ending, sequence, result).await?;
    let found: bool = sqlx::query_scalar(IS_HELD)
        .bind(id.0)
        .fetch_one(&mut *transaction)
        .await?;
    match (held, found) {
        (false, true) => Err(ActionError::Held),
        (true, false) => Err(ActionError::NotHeld),
        _ => Ok(()),
    }
}

/// The right to act under one caller's key, in any process, until it is released or dropped.
pub struct Entered(sqlx::Transaction<'static, Postgres>);

impl Entered {
    /// Whether the connection that holds the right still answers. Once it does not, another
    /// may have taken the key.
    pub async fn is_live(&mut self) -> bool {
        sqlx::query_scalar::<_, bool>(ALIVE)
            .fetch_one(&mut *self.0)
            .await
            .is_ok()
    }

    pub async fn release(self) -> Result<(), ActionError> {
        self.0.rollback().await?;
        Ok(())
    }
}

/// Takes the right to act under `key`, or gives `None` while another holds it. It waits for
/// nothing. `pool` should be kept for this: the connection is held as long as the right is.
pub async fn enter(
    pool: &PgPool,
    caller: Caller<'_>,
    key: &Key,
) -> Result<Option<Entered>, ActionError> {
    let mut transaction = durable::begin(pool).await?;
    sqlx::query(UNBOUNDED).fetch_one(&mut *transaction).await?;
    let entered: bool = sqlx::query_scalar(ENTER)
        .bind(lock_id(caller.name(), key.as_str()))
        .fetch_one(&mut *transaction)
        .await?;
    Ok(entered.then(|| Entered(transaction)))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The audit log's lock.
    const AUDIT: i64 = 7_450_479_463_790_048_372;

    #[test]
    fn the_lock_id_is_of_the_documented_bytes() {
        // The first 8 bytes of SHA-256, computed with Python's hashlib.
        assert_eq!(lock_id("a", "k"), -7_043_230_709_436_012_992);
    }

    #[test]
    fn each_caller_and_key_has_a_lock_of_its_own() {
        let ids = [
            lock_id("a", "k"),
            lock_id("b", "k"),
            lock_id("a", "l"),
            // The same text, divided elsewhere.
            lock_id("a", "bc"),
            lock_id("ab", "c"),
        ];
        let distinct: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(distinct.len(), ids.len());
    }

    #[sqlx::test(migrations = false)]
    async fn no_key_takes_the_lock_of_the_log_or_the_registry(pool: PgPool) {
        let registry: i64 =
            sqlx::query_scalar("select pg_catalog.hashtextextended('geekofio.agent', 0)")
                .fetch_one(&pool)
                .await
                .unwrap();

        for number in 0..10_000 {
            let id = lock_id("Geekofio::Agent::\"a\"", &number.to_string());
            assert!(id != AUDIT && id != registry, "{number}");
        }
    }
}
