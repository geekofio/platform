//! Who each agent is, who made it, and whether it may still act.
//!
//! The database enforces the rules. An agent's row never changes.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use geekofio_gateway::cedar_policy::{Entity, EntityUid, RestrictedExpression};
use sqlx::postgres::types::PgInterval;
use sqlx::postgres::{PgArguments, PgQueryResult};
use sqlx::query::Query;
use sqlx::{PgConnection, PgExecutor, PgPool, Postgres};

use crate::kinds::{self, Kind};
use crate::time::{from_micros, interval};
use crate::{StoreError, Transaction, durable};

/// The most agents a chain can hold, the root included.
pub const MAX_CHAIN: usize = 8;

const AGENT_TYPE: &str = "Geekofio::Agent";

/// How long the expiry sweep waits for a lock. Every call runs it, it holds the registry's
/// lock while it waits for a row, and the next call tries again.
const SWEEP_PATIENCE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub uid: EntityUid,
    pub orchestrator: bool,
    pub kind: Kind,
}

/// An agent and all above it, read at one moment. A chain is read for one decision, and must
/// be refused from `valid_until` on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    agents: Vec<Agent>,
    read_at: SystemTime,
    valid_until: SystemTime,
}

impl Chain {
    /// From the root down. Never empty.
    pub fn agents(&self) -> &[Agent] {
        &self.agents
    }

    pub fn uids(&self) -> Vec<EntityUid> {
        self.agents.iter().map(|agent| agent.uid.clone()).collect()
    }

    /// The database's clock at the read.
    pub fn read_at(&self) -> SystemTime {
        self.read_at
    }

    /// The earliest expiry of any agent in the chain.
    pub fn valid_until(&self) -> SystemTime {
        self.valid_until
    }

    /// Each agent as a Cedar entity whose parent is the one above it.
    pub fn entities(&self) -> Result<Vec<Entity>, StoreError> {
        let mut above = None;
        let mut entities = Vec::with_capacity(self.agents.len());
        for agent in &self.agents {
            let flag = RestrictedExpression::new_bool(agent.orchestrator);
            let entity = Entity::new(
                agent.uid.clone(),
                HashMap::from([("orchestrator".to_owned(), flag)]),
                above.iter().cloned().collect::<HashSet<_>>(),
            )
            .map_err(|_| StoreError::AgentUid(agent.uid.to_string()))?;
            entities.push(entity);
            above = Some(agent.uid.clone());
        }
        Ok(entities)
    }
}

/// A subordinate that may not act yet, with all above it. It has no chain of principals, and
/// like a chain it is read for one decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal(Chain);

impl Proposal {
    /// The proposed subordinate and all above it, for a request whose resource it is.
    pub fn entities(&self) -> Result<Vec<Entity>, StoreError> {
        self.0.entities()
    }

    /// From the root down to the proposed subordinate.
    pub fn uids(&self) -> Vec<EntityUid> {
        self.0.uids()
    }

    /// The proposed subordinate's own kind, which nobody need have approved yet.
    pub fn kind(&self) -> Option<&Kind> {
        self.0.agents.last().map(|agent| &agent.kind)
    }

    pub fn read_at(&self) -> SystemTime {
        self.0.read_at()
    }

    pub fn valid_until(&self) -> SystemTime {
        self.0.valid_until()
    }
}

// Every function, operator and type is schema-qualified, so nothing planted on the search path
// stands in for one.
const CREATE_ROOT: &str = "
    insert into geekofio.agent (uid, orchestrator, expires_at, kind_id)
    select $1, $2,
           '1970-01-01 00:00:00+00'::pg_catalog.timestamptz operator(pg_catalog.+) $3, k.id
      from geekofio.agent_kind k
     where k.name operator(pg_catalog.=) $4
";

// Making a top-level agent of a kind is the steward's approval of it.
const APPROVE_ROOT_KIND: &str = "
    insert into geekofio.agent_kind_approval (kind_id)
    select k.id from geekofio.agent_kind k
     where k.name operator(pg_catalog.=) $1
    on conflict (kind_id, after_stop_id) do nothing
";

const PROPOSE: &str = "
    insert into geekofio.agent (uid, parent_id, expires_at, kind_id)
    select $1, p.id,
           '1970-01-01 00:00:00+00'::pg_catalog.timestamptz operator(pg_catalog.+) $2, k.id
      from geekofio.agent p, geekofio.agent_kind k
     where p.uid operator(pg_catalog.=) $3 and k.name operator(pg_catalog.=) $4
";

const ACTIVATE: &str = "
    insert into geekofio.agent_activation (agent_id)
    select a.id from geekofio.agent a where a.uid operator(pg_catalog.=) $1
";

const RETIRE: &str = "
    insert into geekofio.agent_retirement (agent_id)
    select a.id from geekofio.agent a where a.uid operator(pg_catalog.=) $1
";

const RETIRE_EXPIRED: &str = "
    select geekofio.agent_retire_expired()
";

// Times travel as microseconds since 1970. An agent retired because it expired reads as
// expired.
const LINE: &str = "
    with recursive clock as materialized (select pg_catalog.clock_timestamp() as now),
    line as (
        select a.id, a.parent_id, a.uid, a.orchestrator, a.expires_at, a.kind_id, 1 as steps
          from geekofio.agent a
         where a.uid operator(pg_catalog.=) $1
        union all
        select a.id, a.parent_id, a.uid, a.orchestrator, a.expires_at, a.kind_id,
               l.steps operator(pg_catalog.+) 1
          from line l
          join geekofio.agent a on a.id operator(pg_catalog.=) l.parent_id
         where l.steps operator(pg_catalog.<) $2
    )
    select l.uid,
           l.orchestrator,
           l.parent_id is null as root,
           l.parent_id is null or exists (
               select from geekofio.agent_activation v
                where v.agent_id operator(pg_catalog.=) l.id) as activated,
           exists (
               select from geekofio.agent_retirement r
                where r.agent_id operator(pg_catalog.=) l.id
                  and r.reason operator(pg_catalog.<>) 'expired') as retired,
           l.expires_at operator(pg_catalog.>) c.now and not exists (
               select from geekofio.agent_retirement r
                where r.agent_id operator(pg_catalog.=) l.id
                  and r.reason operator(pg_catalog.=) 'expired') as unexpired,
           (pg_catalog.extract('epoch', l.expires_at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8 as expires,
           (pg_catalog.extract('epoch', c.now)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8 as read,
           k.name as kind,
           (select pg_catalog.array_agg(x.action)
              from geekofio.agent_kind_action x
             where x.kind_id operator(pg_catalog.=) k.id) as kind_actions,
           exists (
               select from geekofio.agent_kind_approval p
                where p.kind_id operator(pg_catalog.=) l.kind_id) as kind_approved,
           exists (
               select from geekofio.agent_kind_retirement t
                where t.kind_id operator(pg_catalog.=) l.kind_id) as kind_retired
      from line l
     cross join clock c
      left join geekofio.agent_kind k on k.id operator(pg_catalog.=) l.kind_id
     order by l.steps desc
";

#[derive(sqlx::FromRow)]
struct Row {
    uid: String,
    orchestrator: bool,
    root: bool,
    activated: bool,
    retired: bool,
    unexpired: bool,
    expires: i64,
    read: i64,
    kind: Option<String>,
    kind_actions: Option<Vec<String>>,
    kind_approved: bool,
    kind_retired: bool,
}

/// Registers an agent with no parent, and opens its ledger account. The pool must hold the
/// steward's role, and doing this approves `kind`.
pub async fn create_root(
    pool: &PgPool,
    agent: &EntityUid,
    orchestrator: bool,
    expires_at: SystemTime,
    kind: &Kind,
) -> Result<(), StoreError> {
    let insert = sqlx::query(CREATE_ROOT)
        .bind(name(agent)?)
        .bind(orchestrator)
        .bind(since_epoch(expires_at)?)
        .bind(kind.name().to_owned());
    // Any role can take the registry's lock, so the wait for it is bounded.
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    kinds::propose(&mut transaction, kind).await?;
    written(run(&mut transaction, insert).await, agent, agent)?;
    sqlx::query(APPROVE_ROOT_KIND)
        .bind(kind.name())
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(())
}

/// Registers a subordinate of `kind`, which cannot act until `activate` and a person has
/// approved the kind. A kind registered with another list is refused, and nothing is written.
pub async fn propose_subordinate(
    pool: &PgPool,
    parent: &EntityUid,
    agent: &EntityUid,
    expires_at: SystemTime,
    kind: &Kind,
) -> Result<(), StoreError> {
    let insert = sqlx::query(PROPOSE)
        .bind(name(agent)?)
        .bind(since_epoch(expires_at)?)
        .bind(name(parent)?)
        .bind(kind.name().to_owned());
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    kinds::propose(&mut transaction, kind).await?;
    written(run(&mut transaction, insert).await, agent, parent)?;
    transaction.commit().await?;
    Ok(())
}

pub async fn activate(pool: &PgPool, agent: &EntityUid) -> Result<(), StoreError> {
    let insert = sqlx::query(ACTIVATE).bind(name(agent)?);
    written(write(pool, insert).await, agent, agent)
}

/// Retires an agent for good, and with it every agent below, and returns up the tree what they
/// have free. The pool must hold the steward's role for a root agent, and the gateway's for any
/// other.
pub async fn retire(pool: &PgPool, agent: &EntityUid) -> Result<(), StoreError> {
    let insert = sqlx::query(RETIRE).bind(name(agent)?);
    written(write(pool, insert).await, agent, agent)
}

/// Retires every agent past its expiry, as [`retire`] does. The pool must hold the gateway's
/// role.
pub async fn retire_expired(pool: &PgPool) -> Result<(), StoreError> {
    let sweep = sqlx::query(RETIRE_EXPIRED);
    let done = write_within(pool, sweep, SWEEP_PATIENCE).await;
    done.map(drop).map_err(|error| {
        if durable::timed_out(&error) {
            StoreError::AgentBusy
        } else {
            StoreError::Database(error)
        }
    })
}

/// [`activate`] inside `transaction`.
pub async fn activate_in(
    transaction: &mut Transaction,
    agent: &EntityUid,
) -> Result<(), StoreError> {
    write_in(transaction, ACTIVATE, agent).await
}

/// [`retire`] inside `transaction`.
pub async fn retire_in(transaction: &mut Transaction, agent: &EntityUid) -> Result<(), StoreError> {
    write_in(transaction, RETIRE, agent).await
}

async fn write_in(
    transaction: &mut Transaction,
    statement: &'static str,
    agent: &EntityUid,
) -> Result<(), StoreError> {
    let doubted = transaction.doubt();
    let done = match name(agent) {
        Ok(name) => {
            let done = run(transaction, sqlx::query(statement).bind(name)).await;
            written(done, agent, agent)
        }
        Err(error) => Err(error),
    };
    transaction.settle(doubted, done.is_ok());
    done
}

/// The chain of an agent that may act: it and all above it are active.
pub async fn chain(executor: impl PgExecutor<'_>, agent: &EntityUid) -> Result<Chain, StoreError> {
    read(executor, agent, false).await
}

/// A proposed subordinate, under agents that may act.
pub async fn proposal(
    executor: impl PgExecutor<'_>,
    agent: &EntityUid,
) -> Result<Proposal, StoreError> {
    read(executor, agent, true).await.map(Proposal)
}

/// The uids from the root down to `agent`, whatever state they are in, for the log of a
/// refusal. It says nothing about who may act.
pub async fn lineage(pool: &PgPool, agent: &EntityUid) -> Result<Vec<EntityUid>, StoreError> {
    let rows = line(pool, agent).await?;
    if rows.is_empty() {
        return Err(StoreError::AgentUnknown(agent.to_string()));
    }
    rows.into_iter().map(|row| parse(row.uid)).collect()
}

/// The agents from the root down to `agent` with their kinds, whatever state they are in, and
/// none if it is not registered. It says nothing about who may act.
pub async fn registered(
    executor: impl PgExecutor<'_>,
    agent: &EntityUid,
) -> Result<Vec<Agent>, StoreError> {
    let rows = line(executor, agent).await?;
    rows.into_iter()
        .map(|row| {
            Ok(Agent {
                kind: Kind::stored(row.kind, row.kind_actions, &row.uid)?,
                orchestrator: row.orchestrator,
                uid: parse(row.uid)?,
            })
        })
        .collect()
}

/// The agent's row and those above it, from the top down.
async fn line(executor: impl PgExecutor<'_>, agent: &EntityUid) -> Result<Vec<Row>, StoreError> {
    Ok(sqlx::query_as(LINE)
        .bind(name(agent)?)
        .bind(i32::try_from(MAX_CHAIN).map_err(|_| StoreError::AgentTooDeep)?)
        .fetch_all(executor)
        .await?)
}

async fn read(
    executor: impl PgExecutor<'_>,
    agent: &EntityUid,
    proposed: bool,
) -> Result<Chain, StoreError> {
    let rows = line(executor, agent).await?;
    match rows.first() {
        None => return Err(StoreError::AgentUnknown(agent.to_string())),
        Some(top) if !top.root && rows.len() >= MAX_CHAIN => return Err(StoreError::AgentTooDeep),
        Some(top) if !top.root => return Err(StoreError::AgentOrphan(agent.to_string())),
        Some(_) => {}
    }
    let last = rows.len().saturating_sub(1);
    let mut agents = Vec::with_capacity(rows.len());
    let mut read_at = None;
    let mut valid_until: Option<SystemTime> = None;
    for (place, row) in rows.into_iter().enumerate() {
        let awaited = proposed && place == last;
        if row.retired {
            return Err(StoreError::AgentRetired(row.uid));
        }
        if !row.unexpired {
            return Err(StoreError::AgentExpired(row.uid));
        }
        if awaited && row.activated {
            return Err(StoreError::AgentNotProposed(row.uid));
        }
        if !awaited && !row.activated {
            return Err(StoreError::AgentProposed(row.uid));
        }
        let kind = Kind::stored(row.kind, row.kind_actions, &row.uid)?;
        if row.kind_retired {
            return Err(StoreError::KindRetired(row.uid));
        }
        // An agent that acts has been created, so any approval of its kind stands.
        if !awaited && !row.kind_approved {
            return Err(StoreError::KindUnapproved(row.uid));
        }
        let expires = from_micros(row.expires).ok_or(StoreError::Time)?;
        valid_until = Some(valid_until.map_or(expires, |earliest| earliest.min(expires)));
        read_at = from_micros(row.read);
        agents.push(Agent {
            uid: parse(row.uid)?,
            orchestrator: row.orchestrator,
            kind,
        });
    }
    let (Some(read_at), Some(valid_until)) = (read_at, valid_until) else {
        return Err(StoreError::Time);
    };
    Ok(Chain {
        agents,
        read_at,
        valid_until,
    })
}

/// The text an agent is stored under.
fn name(agent: &EntityUid) -> Result<String, StoreError> {
    let text = agent.to_string();
    if agent.type_name().to_string() == AGENT_TYPE {
        Ok(text)
    } else {
        Err(StoreError::AgentUid(text))
    }
}

/// Only the canonical spelling is read, so that no two rows name one agent.
fn parse(stored: String) -> Result<EntityUid, StoreError> {
    match stored.parse::<EntityUid>() {
        Ok(uid) if name(&uid)? == stored => Ok(uid),
        _ => Err(StoreError::AgentUid(stored)),
    }
}

fn since_epoch(time: SystemTime) -> Result<PgInterval, StoreError> {
    interval(
        time.duration_since(UNIX_EPOCH)
            .map_err(|_| StoreError::Period)?,
    )
}

async fn write(
    pool: &PgPool,
    insert: Query<'static, Postgres, PgArguments>,
) -> Result<PgQueryResult, sqlx::Error> {
    // Any role can take the registry's lock, so the wait for it is bounded.
    write_within(pool, insert, durable::PATIENCE).await
}

/// [`write`], waiting `patience` for each lock.
async fn write_within(
    pool: &PgPool,
    insert: Query<'static, Postgres, PgArguments>,
    patience: Duration,
) -> Result<PgQueryResult, sqlx::Error> {
    let mut transaction = durable::begin_bounded(pool, patience).await?;
    let done = run(&mut transaction, insert).await?;
    transaction.commit().await?;
    Ok(done)
}

async fn run(
    transaction: &mut PgConnection,
    insert: Query<'static, Postgres, PgArguments>,
) -> Result<PgQueryResult, sqlx::Error> {
    insert.execute(&mut *transaction).await
}

/// An insert that selected no agent wrote nothing. `sought` is the agent it selected by.
fn written(
    done: Result<PgQueryResult, sqlx::Error>,
    agent: &EntityUid,
    sought: &EntityUid,
) -> Result<(), StoreError> {
    let done = done.map_err(|error| refusal(error, agent, sought))?;
    if done.rows_affected() == 1 {
        Ok(())
    } else {
        Err(StoreError::AgentUnknown(sought.to_string()))
    }
}

/// Names the rule of the registry that a write broke.
fn refusal(error: sqlx::Error, agent: &EntityUid, sought: &EntityUid) -> StoreError {
    if durable::timed_out(&error) {
        return StoreError::AgentBusy;
    }
    let constraint = error.as_database_error().and_then(|e| e.constraint());
    let agent = agent.to_string();
    match constraint {
        Some("agent_uid_once") => StoreError::AgentTaken(agent),
        Some("agent_uid_length") => StoreError::AgentUid(agent),
        Some("agent_parent_is_active") => StoreError::AgentParentInactive(sought.to_string()),
        Some("agent_expires_within_parent") => StoreError::AgentOutlivesParent(agent),
        Some("agent_expires_after_creation") => StoreError::AgentExpired(agent),
        Some("agent_depth_bounded") => StoreError::AgentTooDeep,
        Some("agent_one_orchestrator") => StoreError::AgentSecondOrchestrator,
        Some("agent_activation_of_a_proposal" | "agent_activation_once") => {
            StoreError::AgentNotProposed(agent)
        }
        Some("agent_retirement_once") => StoreError::AgentRetired(agent),
        Some("agent_kind_within_parent") => StoreError::KindWider(agent),
        Some("agent_activation_of_an_approved_kind") => StoreError::KindUnapproved(agent),
        Some("agent_kind_not_retired") => StoreError::KindRetired(agent),
        _ => StoreError::Database(error),
    }
}
