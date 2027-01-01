//! The agents and their budgets.

use std::collections::HashMap;
use std::time::{Duration, UNIX_EPOCH};

use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_store::agents;
use geekofio_store::kinds::Kind;
use geekofio_store::ledger::{self, Account, LedgerError};
use sqlx::PgPool;

use crate::cli::NewRoot;
use crate::failure::{Failure, confirmed, unsure};
use crate::kinds;
use crate::report::Report;
use crate::text::{SHOWN, escape, money, say, utc};

const AGENTS: &str = "
    select a.id, a.parent_id, a.uid, a.orchestrator,
        pg_catalog.extract('epoch', a.expires_at)::pg_catalog.int8 as expires,
        a.expires_at operator(pg_catalog.<=) pg_catalog.clock_timestamp() or exists (
            select from geekofio.agent_retirement r
             where r.agent_id operator(pg_catalog.=) a.id
               and r.reason operator(pg_catalog.=) 'expired') as expired,
        a.parent_id is not null and not exists (
            select from geekofio.agent_activation v
             where v.agent_id operator(pg_catalog.=) a.id) as proposed,
        exists (
            select from geekofio.agent_retirement r
             where r.agent_id operator(pg_catalog.=) a.id
               and r.reason operator(pg_catalog.<>) 'expired') as retired
      from geekofio.agent a
     order by a.id desc
";

/// Whether an agent may act. A later one outranks an earlier, and each covers those below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Active,
    Proposed,
    Expired,
    Retired,
}

impl Status {
    fn word(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Proposed => "proposed",
            Self::Expired => "expired",
            Self::Retired => "retired",
        }
    }
}

#[derive(sqlx::FromRow)]
pub(crate) struct Agent {
    id: i64,
    parent_id: Option<i64>,
    uid: String,
    orchestrator: bool,
    expires: i64,
    expired: bool,
    proposed: bool,
    retired: bool,
}

impl Agent {
    fn own_status(&self) -> Status {
        match () {
            () if self.retired => Status::Retired,
            () if self.expired => Status::Expired,
            () if self.proposed => Status::Proposed,
            () => Status::Active,
        }
    }
}

async fn all(pool: &PgPool) -> Result<Vec<Agent>, Failure> {
    Ok(sqlx::query_as(AGENTS).fetch_all(pool).await?)
}

/// The account's balance, or none if the agent has no account.
async fn balance(pool: &PgPool, uid: &str) -> Result<Option<i64>, Failure> {
    match ledger::balance(pool, Account::Agent(uid)).await {
        Ok(micros) => Ok(Some(micros)),
        Err(LedgerError::UnknownAccount) => Ok(None),
        // A read, so it says nothing of what was written.
        Err(LedgerError::Busy) => Err(Failure::Refused(
            "the balance could not be read: the database is busy".to_owned(),
        )),
        Err(error) => Err(error.into()),
    }
}

async fn line(
    pool: &PgPool,
    out: &mut Report<'_>,
    agent: &Agent,
    status: Status,
) -> Result<(), Failure> {
    let until = u64::try_from(agent.expires)
        .ok()
        .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)));
    let balance = balance(pool, &agent.uid)
        .await?
        .map_or_else(|| "no account".to_owned(), money);
    let role = if agent.orchestrator {
        ", orchestrator"
    } else {
        ""
    };
    say!(
        out,
        "{}{role}, until {}, {balance}",
        status.word(),
        until.map_or_else(|| "?".to_owned(), utc)
    );
    out.field("", &escape(&agent.uid), Some(SHOWN));
    Ok(())
}

/// The roots, oldest first.
pub(crate) async fn roots(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    for agent in all(pool).await?.iter().rev() {
        if agent.parent_id.is_none() {
            line(pool, out, agent, agent.own_status()).await?;
        }
    }
    Ok(())
}

pub(crate) async fn list(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    // Youngest first, so that popping a stack visits the oldest first.
    let mut below: HashMap<Option<i64>, Vec<Agent>> = HashMap::new();
    for agent in all(pool).await? {
        below.entry(agent.parent_id).or_default().push(agent);
    }
    let mut stack: Vec<(usize, Status, Agent)> = below
        .remove(&None)
        .unwrap_or_default()
        .into_iter()
        .map(|root| (0, Status::Active, root))
        .collect();
    say!(out, "agents, each under its parent");
    while let Some((depth, above, agent)) = stack.pop() {
        let status = above.max(agent.own_status());
        say!(out);
        say!(out, "depth {depth}");
        line(pool, out, &agent, status).await?;
        let children = below.remove(&Some(agent.id)).unwrap_or_default();
        stack.extend(children.into_iter().map(|child| (depth + 1, status, child)));
    }
    if !below.is_empty() {
        return Err(Failure::Database(
            "some agents have no path to a root: the registry has been altered".to_owned(),
        ));
    }
    Ok(())
}

fn uid(name: &str) -> Result<EntityUid, Failure> {
    format!(r#"Geekofio::Agent::"{name}""#)
        .parse()
        .map_err(|_| Failure::Usage("that does not name an agent".to_owned()))
}

pub(crate) async fn create_root(
    pool: &PgPool,
    new: &NewRoot,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    let agent = uid(&new.name)?;
    let kind = Kind::new(new.kind.as_str(), new.actions.iter().cloned())
        .map_err(|error| Failure::Usage(error.to_string()))?;
    let role = if new.orchestrator {
        "the orchestrator, a root agent"
    } else {
        "a root agent"
    };
    say!(
        out,
        "create {agent} as {role}, expiring {}",
        utc(new.expires)
    );
    say!(out, "of this kind, which creating it approves:");
    out.field("kind", &escape(kind.name()), None);
    out.field("may", &kinds::actions(&kind), None);
    say!(out, "an agent's entry never changes, and nor does a kind");
    confirmed(new.yes)?;
    out.sending();
    agents::create_root(pool, &agent, new.orchestrator, new.expires, &kind)
        .await
        .map_err(unsure)?;
    out.written();
    say!(out, "created {agent}");
    say!(
        out,
        "it has nothing until a spending cap is set and `allowance set` gives it an allowance"
    );
    Ok(())
}

pub(crate) async fn set_allowance(
    pool: &PgPool,
    name: &str,
    amount: i64,
    yes: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    let agent = uid(name)?.to_string();
    let registered = all(pool)
        .await?
        .into_iter()
        .find(|known| known.uid == agent)
        .ok_or_else(|| Failure::Refused(format!("no agent is registered as {agent}")))?;
    if registered.parent_id.is_some() {
        return Err(Failure::Refused(format!(
            "{agent} is not a root agent: its parent sets its allowance"
        )));
    }
    let status = registered.own_status();
    if status != Status::Active {
        return Err(Failure::Refused(format!("{agent} is {}", status.word())));
    }
    let Some(before) = balance(pool, &agent).await? else {
        return Err(Failure::Refused(format!("{agent} has no ledger account")));
    };
    let allowance = ledger::allowance(pool, &agent).await?;
    say!(
        out,
        "set the monthly allowance of {agent} to {}",
        money(amount)
    );
    say!(out, "allowance before: {}", money(allowance));
    say!(out, "balance before: {}", money(before));
    if amount == 0 {
        say!(
            out,
            "THIS WITHDRAWS the allowance, from it and all below it"
        );
    } else if amount < allowance {
        say!(
            out,
            "THIS LOWERS the allowance: it and all below it can lose money at once"
        );
    }
    confirmed(yes)?;
    out.sending();
    ledger::set_allowance(pool, &agent, amount)
        .await
        .map_err(unsure)?;
    out.written();
    match balance(pool, &agent).await {
        Ok(after) => say!(
            out,
            "set. balance after: {}",
            after.map_or_else(|| "no account".to_owned(), money)
        ),
        Err(failure) => {
            say!(out, "set.");
            out.unconfirmed(failure);
        }
    }
    Ok(())
}

pub(crate) async fn retire(
    pool: &PgPool,
    name: &str,
    yes: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    let agent = uid(name)?;
    let text = agent.to_string();
    let registry = all(pool).await?;
    let Some(registered) = registry.iter().find(|known| known.uid == text) else {
        return Err(Failure::Refused(format!(
            "no agent is registered as {text}: nothing was written"
        )));
    };
    if registered.parent_id.is_some() {
        return Err(Failure::Refused(format!(
            "{text} is not a root agent: its parent retires it"
        )));
    }
    let status = registered.own_status();
    if status != Status::Active {
        return Err(Failure::Refused(format!("{text} is {}", status.word())));
    }
    // Youngest first, so reversed each parent comes before its children.
    let mut subtree = vec![registered.id];
    for known in registry.iter().rev() {
        if known.parent_id.is_some_and(|id| subtree.contains(&id)) && !known.retired {
            subtree.push(known.id);
        }
    }
    say!(out, "retire {text} and every agent below it");
    say!(out, "agents below it: {}", subtree.len() - 1);
    say!(
        out,
        "what they have free goes back to the funding source. This cannot be undone"
    );
    confirmed(yes)?;
    out.sending();
    agents::retire(pool, &agent).await.map_err(unsure)?;
    out.written();
    say!(out, "retired {text}");
    Ok(())
}
