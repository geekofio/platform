//! Kinds of agent, charter 2.11: a name and the list of actions an agent of that kind may take.
//!
//! A kind's list never changes, and a person approves it once.

use std::collections::BTreeSet;

use geekofio_gateway::cedar_policy::EntityUid;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgExecutor, PgPool};

use crate::agents::Chain;
use crate::{StoreError, Transaction};

/// The context attributes of a create that say which kind it is. The service writes them, the
/// database approves the kind they name, and the steward is shown its list.
pub const KIND_NAME: &str = "kindName";
pub const KIND_ACTIONS_HASH: &str = "kindActionsHash";

pub const MAX_KIND_ACTIONS: usize = 64;

/// The actions this build knows, in byte order. A kind is registered with no other.
pub const ACTIONS: [&str; 19] = [
    "accessCredential",
    "changeWorkerProfile",
    "contactOutsideParty",
    "createOutsideAccount",
    "createSubordinate",
    "extendLease",
    "fundSubordinate",
    "makeRealPayment",
    "modifyRules",
    "proposeAmendment",
    "publishExport",
    "readFinding",
    "readLedgerEntry",
    "readPublicPage",
    "readTask",
    "recordSimulatedLedgerEntry",
    "retireSubordinate",
    "writeFinding",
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

const APPROVED: &str = "
    select exists (
        select from geekofio.agent_kind_approval p
          join geekofio.agent_kind k on k.id operator(pg_catalog.=) p.kind_id
         where k.name operator(pg_catalog.=) $1)
";

const PUBLIC: &str = "
    select k.name,
           (select pg_catalog.array_agg(a.action)
              from geekofio.agent_kind_action a
             where a.kind_id operator(pg_catalog.=) k.id)
      from geekofio.agent_kind_approval p
      join geekofio.agent_kind k on k.id operator(pg_catalog.=) p.kind_id
     order by k.name collate pg_catalog.\"C\"
";

type Row = (Option<String>, Option<Vec<String>>);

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

/// Whether a person has approved the kind `name`.
pub async fn approved(executor: impl PgExecutor<'_>, name: &str) -> Result<bool, StoreError> {
    Ok(sqlx::query_scalar(APPROVED)
        .bind(name)
        .fetch_one(executor)
        .await?)
}

/// The approved kinds by name, which is the public list of charter 2.11.
pub async fn public(pool: &PgPool) -> Result<Vec<Kind>, StoreError> {
    let rows: Vec<Row> = sqlx::query_as(PUBLIC).fetch_all(pool).await?;
    rows.into_iter()
        .map(|(name, actions)| {
            let whose = name.clone().unwrap_or_default();
            Kind::stored(name, actions, &whose)
        })
        .collect()
}
