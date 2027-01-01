//! A decision in the log, and the entries that follow it.
//!
//! Reading the log: an `allow` entry is the most that can have been permitted. If a later
//! `overtaken` entry names its sequence and hash, in `cancelsSequence` and `cancelsHash`, it
//! gave no permit. Without one it may still have given none. A `done` entry that names it, in
//! `completesSequence` and `completesHash`, says the gateway carried it out, and the two were
//! committed with the effect.

use geekofio_audit::{Entry, Outcome};
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid, RestrictedExpression};
use geekofio_gateway::{ActionRequest, Decision};
use geekofio_store::approval::{Proposal, RequestId};
use geekofio_store::lease::LeaseReading;
use geekofio_store::stop::StopId;
use geekofio_store::{StoreError, Transaction, audit};
use sqlx::PgPool;

use crate::request::to_context;
use crate::{Gateway, ServiceError};

type Pairs = Vec<(String, RestrictedExpression)>;

/// What the request the engine judges and the ones the log records have in common.
pub(crate) struct Subject {
    pub(crate) chain: Vec<EntityUid>,
    pub(crate) action: EntityUid,
    pub(crate) resource: EntityUid,
    pub(crate) reading: LeaseReading,
}

impl Subject {
    pub(crate) fn request<'a>(
        &'a self,
        context: &'a Context,
        entities: &'a Entities,
    ) -> ActionRequest<'a> {
        ActionRequest {
            chain: &self.chain,
            action: &self.action,
            resource: &self.resource,
            context,
            entities,
            now: self.reading.now,
            lease_expires_at: self.reading.expires_at,
        }
    }

    pub(crate) async fn append(
        &self,
        pool: &PgPool,
        record: &Pairs,
        decision: &Decision,
    ) -> Result<Entry, ServiceError> {
        let context = to_context(record.clone()).map_err(ServiceError::Name)?;
        let none = Entities::empty();
        audit::append(pool, &self.request(&context, &none), decision)
            .await
            .map_err(ServiceError::Log)
    }

    /// [`Subject::append`] inside `transaction`, for any outcome.
    pub(crate) async fn append_in(
        &self,
        transaction: &mut Transaction,
        record: &Pairs,
        outcome: &Outcome,
    ) -> Result<Entry, ServiceError> {
        let context = to_context(record.clone()).map_err(ServiceError::Name)?;
        let none = Entities::empty();
        audit::append_in(transaction, &self.request(&context, &none), outcome)
            .await
            .map_err(ServiceError::Log)
    }
}

/// A decision that is not yet in the log.
pub(crate) struct Judged {
    pub(crate) subject: Subject,
    /// The call's parameters and what the gateway worked out.
    pub(crate) record: Pairs,
    /// The proposed subordinate this call registered, to be retired if it is refused.
    pub(crate) registered: Option<EntityUid>,
    /// The subordinate's monthly allowance if a create or a fund is carried out.
    pub(crate) allowance_after: Option<i64>,
    pub(crate) decision: Decision,
}

impl Judged {
    /// What the approval queue files and matches a claim against. `context` is the record's.
    pub(crate) fn proposal<'a>(&'a self, context: &'a Context) -> Proposal<'a> {
        Proposal {
            chain: &self.subject.chain,
            action: &self.subject.action,
            resource: &self.subject.resource,
            context,
        }
    }
}

/// A decision that is in the log.
pub(crate) struct Logged {
    subject: Subject,
    /// The call's parameters and what the gateway worked out.
    record: Pairs,
    context: Context,
    pub(crate) resource: EntityUid,
    pub(crate) registered: Option<EntityUid>,
    pub(crate) entry: Entry,
    pub(crate) decision: Decision,
}

impl Logged {
    pub(crate) fn new(
        subject: Subject,
        record: Pairs,
        registered: Option<EntityUid>,
        entry: Entry,
        decision: Decision,
    ) -> Result<Self, ServiceError> {
        Ok(Self {
            context: to_context(record.clone()).map_err(ServiceError::Name)?,
            resource: subject.resource.clone(),
            subject,
            record,
            registered,
            entry,
            decision,
        })
    }

    /// The latest stop when the decision was made.
    pub(crate) fn stop(&self) -> Option<StopId> {
        self.subject.reading.stop
    }

    /// What the approval queue files and matches a claim against. For a claim that goes to
    /// the queue it does not name the request, so that the claim digests as the call did.
    pub(crate) fn proposal(&self) -> Proposal<'_> {
        Proposal {
            chain: &self.subject.chain,
            action: &self.subject.action,
            resource: &self.subject.resource,
            context: &self.context,
        }
    }
}

/// The context key that says which request an entry claims.
pub(crate) fn approval_named(id: RequestId) -> (String, RestrictedExpression) {
    let id = RestrictedExpression::new_long(id.0);
    ("approvalRequest".to_owned(), id)
}

/// The context keys that say which entry an `overtaken` one cancels.
fn cancelled(entry: &Entry) -> Result<Pairs, ServiceError> {
    named(["cancelsSequence", "cancelsHash"], entry)
}

/// The context keys that say which `allow` entry a `done` one completes.
pub(crate) fn completed(entry: &Entry) -> Result<Pairs, ServiceError> {
    named(["completesSequence", "completesHash"], entry)
}

fn named([number_key, hash_key]: [&str; 2], entry: &Entry) -> Result<Pairs, ServiceError> {
    let sequence = entry.sequence;
    let number = i64::try_from(sequence)
        .map_err(|_| ServiceError::Log(StoreError::Unstorable { sequence }))?;
    let hash = entry
        .hash
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(vec![
        (
            number_key.to_owned(),
            RestrictedExpression::new_long(number),
        ),
        (hash_key.to_owned(), RestrictedExpression::new_string(hash)),
    ])
}

impl Gateway {
    /// Writes another entry about the same request, naming the approval it claims and the
    /// `allow` entry it cancels, if any. The keys are the gateway's: no call supplies one.
    pub(crate) async fn append(
        &self,
        logged: &Logged,
        claim: Option<RequestId>,
        cancels: Option<&Entry>,
        decision: &Decision,
    ) -> Result<Entry, ServiceError> {
        let mut record = logged.record.clone();
        record.extend(claim.map(approval_named));
        if let Some(entry) = cancels {
            record.extend(cancelled(entry)?);
        }
        logged.subject.append(&self.pool, &record, decision).await
    }
}
