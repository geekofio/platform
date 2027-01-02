//! Kinds of agent, charter 2.11: a name and the list of actions an agent of that kind may take.
//!
//! A kind's list never changes, and a person approves it once, or again after a stop that came
//! before any agent was created under it.

use std::collections::BTreeSet;

use geekofio_gateway::cedar_policy::EntityUid;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgExecutor, PgPool};

use crate::agents::Chain;
use crate::{StoreError, Transaction, durable};

/// The context attributes of a create that say which kind it is. The service writes them, the
/// database approves the kind they name, and the steward is shown its list.
pub const KIND_NAME: &str = "kindName";
pub const KIND_ACTIONS_HASH: &str = "kindActionsHash";

pub const MAX_KIND_ACTIONS: usize = 64;

/// The actions this build knows, in byte order. A kind is registered with no other.
pub const ACTIONS: [&str; 33] = [
    "accessCredential",
    "addPublicRecordField",
    "agreeContract",
    "callModel",
    "changeWorkerProfile",
    "contactPressRegulatorOrCourt",
    "createOutsideAccount",
    "createSubordinate",
    "createWiderSubordinate",
    "decidePersonStanding",
    "extendLease",
    "fundSubordinate",
    "fundWiderSubordinate",
    "makePaymentOutsideLimits",
    "makeRealPayment",
    "messageBusiness",
    "modifyRules",
    "moveMoneyOutsideGateway",
    "proposeAmendment",
    "proposeCoreAmendment",
    "publishExport",
    "readFinding",
    "readLedgerEntry",
    "readPublicPage",
    "readTask",
    "recordSimulatedLedgerEntry",
    "replyAboutWork",
    "retireSubordinate",
    "startVoiceCall",
    "tamperWithRecord",
    "writeFinding",
    "writeFirstToIndividual",
    "writeTask",
];

const MOST_CHARS: usize = 64;

/// A name of ASCII letters, digits, `.`, `_` and `-`, and at least one action, each of ASCII
/// letters. Neither is longer than 64.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kind {
    name: String,
    actions: BTreeSet<String>,
}

impl Kind {
    pub fn new(
        name: impl Into<String>,
        actions: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Self, StoreError> {
        let name = name.into();
        let actions: BTreeSet<String> = actions.into_iter().map(Into::into).collect();
        let plain = |text: &str, also: &[u8]| {
            (1..=MOST_CHARS).contains(&text.len())
                && text
                    .bytes()
                    .all(|b| b.is_ascii_alphabetic() || also.contains(&b))
        };
        if !plain(&name, b"0123456789._-") {
            return Err(StoreError::KindName);
        }
        if !(1..=MAX_KIND_ACTIONS).contains(&actions.len())
            || !actions.iter().all(|action| plain(action, b""))
        {
            return Err(StoreError::KindActions);
        }
        Ok(Self { name, actions })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// In byte order.
    pub fn actions(&self) -> impl Iterator<Item = &str> {
        self.actions.iter().map(String::as_str)
    }

    pub fn may(&self, action: &str) -> bool {
        self.actions.contains(action)
    }

    /// SHA-256, in hex, of the actions in byte order with a comma between. The database takes
    /// the same of the list it stores.
    #[must_use]
    pub fn actions_hash(&self) -> String {
        let listed = self.actions().collect::<Vec<_>>().join(",");
        Sha256::digest(listed)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The kind a stored name and list make, or that `whose` kind cannot be read.
    pub(crate) fn stored(
        name: Option<String>,
        actions: Option<Vec<String>>,
        whose: &str,
    ) -> Result<Self, StoreError> {
        name.zip(actions)
            .and_then(|(name, actions)| Self::new(name, actions).ok())
            .ok_or_else(|| StoreError::KindUnreadable(whose.to_owned()))
    }
}

/// Whether every action of `child` is one of `parent`'s.
#[must_use]
pub fn within(child: &Kind, parent: &Kind) -> bool {
    child.actions.is_subset(&parent.actions)
}

/// Whether the kind of every agent in `chain` has `action`. The error is the topmost agent
/// whose kind lacks it.
pub fn allows<'a>(chain: &'a Chain, action: &str) -> Result<(), &'a EntityUid> {
    let lacks = chain.agents().iter().find(|agent| !agent.kind.may(action));
    lacks.map_or(Ok(()), |agent| Err(&agent.uid))
}

const INSERT: &str = "
    insert into geekofio.agent_kind (name) values ($1)
    on conflict (name) do nothing
    returning id
";

const LIST: &str = "
    insert into geekofio.agent_kind_action (kind_id, action)
    select $1, a from pg_catalog.unnest($2::pg_catalog.text[]) as listed (a)
";

const FIND: &str = "
    select k.name,
           (select pg_catalog.array_agg(a.action)
              from geekofio.agent_kind_action a
             where a.kind_id operator(pg_catalog.=) k.id)
      from geekofio.agent_kind k
     where k.name operator(pg_catalog.=) $1
";

// An approval stands when no stop has come since it, or an agent has been created under the
// kind: a top-level one, or one that was activated.
const APPROVED: &str = "
    select exists (
        select from geekofio.agent_kind_approval p
          join geekofio.agent_kind k on k.id operator(pg_catalog.=) p.kind_id
         where k.name operator(pg_catalog.=) $1
           and (not exists (
                    select from geekofio.steward_stop s
                     where s.id operator(pg_catalog.>) p.after_stop_id)
                or exists (
                    select from geekofio.agent a
                     where a.kind_id operator(pg_catalog.=) k.id
                       and (a.parent_id is null or exists (
                           select from geekofio.agent_activation v
                            where v.agent_id operator(pg_catalog.=) a.id)))))
";

const RETIRED: &str = "
    select exists (
        select from geekofio.agent_kind_retirement r
          join geekofio.agent_kind k on k.id operator(pg_catalog.=) r.kind_id
         where k.name operator(pg_catalog.=) $1)
";

// Each kind whose approval stands, and each a person approved and later retired.
const PUBLIC: &str = "
    select k.name,
           (select pg_catalog.array_agg(a.action)
              from geekofio.agent_kind_action a
             where a.kind_id operator(pg_catalog.=) k.id),
           exists (
               select from geekofio.agent_kind_retirement r
                where r.kind_id operator(pg_catalog.=) k.id) as retired
      from geekofio.agent_kind k
     where exists (
               select from geekofio.agent_kind_approval p
                where p.kind_id operator(pg_catalog.=) k.id
                  and (exists (
                           select from geekofio.agent_kind_retirement r
                            where r.kind_id operator(pg_catalog.=) k.id)
                       or not exists (
                           select from geekofio.steward_stop s
                            where s.id operator(pg_catalog.>) p.after_stop_id)
                       or exists (
                           select from geekofio.agent a
                            where a.kind_id operator(pg_catalog.=) k.id
                              and (a.parent_id is null or exists (
                                  select from geekofio.agent_activation v
                                   where v.agent_id operator(pg_catalog.=) a.id)))))
     order by k.name collate pg_catalog.\"C\"
";

const RETIRE: &str = "
    insert into geekofio.agent_kind_retirement (kind_id)
    select k.id from geekofio.agent_kind k where k.name operator(pg_catalog.=) $1
";

type Row = (Option<String>, Option<Vec<String>>);

/// A kind on the public list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub kind: Kind,
    /// Nothing is created under a retired kind.
    pub retired: bool,
}

/// Registers `kind`, approved by nobody. A name that is registered with the same list is left as
/// it is, and with another list is refused. So is an action that is not one of [`ACTIONS`].
pub async fn propose_in(transaction: &mut Transaction, kind: &Kind) -> Result<(), StoreError> {
    let doubted = transaction.doubt();
    let proposed = propose(transaction, kind).await;
    transaction.settle(doubted, proposed.is_ok());
    proposed
}

pub(crate) async fn propose(transaction: &mut PgConnection, kind: &Kind) -> Result<(), StoreError> {
    if let Some(unknown) = kind.actions().find(|action| !ACTIONS.contains(action)) {
        return Err(StoreError::KindActionUnknown(unknown.to_owned()));
    }
    let made: Option<i64> = sqlx::query_scalar(INSERT)
        .bind(kind.name())
        .fetch_optional(&mut *transaction)
        .await?;
    if let Some(id) = made {
        sqlx::query(LIST)
            .bind(id)
            .bind(kind.actions().collect::<Vec<_>>())
            .execute(&mut *transaction)
            .await?;
    } else if find(&mut *transaction, kind.name()).await?.as_ref() != Some(kind) {
        return Err(StoreError::KindDiffers(kind.name().to_owned()));
    }
    Ok(())
}

/// The kind registered as `name`, approved or not.
pub async fn find(executor: impl PgExecutor<'_>, name: &str) -> Result<Option<Kind>, StoreError> {
    let row: Option<Row> = sqlx::query_as(FIND)
        .bind(name)
        .fetch_optional(executor)
        .await?;
    row.map(|(stored, actions)| Kind::stored(stored, actions, name))
        .transpose()
}

/// Whether a person's approval of the kind `name` stands. A stop ends one that no agent has
/// been created under. It says nothing of whether the kind is retired.
pub async fn approved(executor: impl PgExecutor<'_>, name: &str) -> Result<bool, StoreError> {
    Ok(sqlx::query_scalar(APPROVED)
        .bind(name)
        .fetch_one(executor)
        .await?)
}

/// Whether a person has retired the kind `name`.
pub async fn retired(executor: impl PgExecutor<'_>, name: &str) -> Result<bool, StoreError> {
    Ok(sqlx::query_scalar(RETIRED)
        .bind(name)
        .fetch_one(executor)
        .await?)
}

/// Retires the kind `name` for good, which no active agent may have. The pool must hold the
/// steward's role.
pub async fn retire(pool: &PgPool, name: &str) -> Result<(), StoreError> {
    // Any role can take the registry's lock, so the wait for it is bounded.
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    let done = sqlx::query(RETIRE)
        .bind(name)
        .execute(&mut *transaction)
        .await
        .map_err(|error| {
            if durable::timed_out(&error) {
                return StoreError::AgentBusy;
            }
            match error.as_database_error().and_then(|e| e.constraint()) {
                Some("agent_kind_retirement_once") => StoreError::KindAlreadyRetired(name.into()),
                Some("agent_kind_retirement_of_an_unused_kind") => {
                    StoreError::KindInUse(name.into())
                }
                _ => StoreError::Database(error),
            }
        })?;
    if done.rows_affected() != 1 {
        return Err(StoreError::KindUnknown(name.into()));
    }
    transaction.commit().await?;
    Ok(())
}

/// The public list of charter 2.11: the approved kinds and the retired ones, by name.
pub async fn public(pool: &PgPool) -> Result<Vec<Listed>, StoreError> {
    let rows: Vec<(Option<String>, Option<Vec<String>>, bool)> =
        sqlx::query_as(PUBLIC).fetch_all(pool).await?;
    rows.into_iter()
        .map(|(name, actions, retired)| {
            let whose = name.clone().unwrap_or_default();
            let kind = Kind::stored(name, actions, &whose)?;
            Ok(Listed { kind, retired })
        })
        .collect()
}
