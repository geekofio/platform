//! A decision in the log, and the entries that follow it.

use geekofio_audit::Entry;
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid, RestrictedExpression};
use geekofio_gateway::{ActionRequest, Decision};
use geekofio_store::approval::{Proposal, RequestId};
use geekofio_store::audit;
use geekofio_store::lease::LeaseReading;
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

    /// What the approval queue files and matches a claim against. It never names a request,
    /// so that a claim digests as the call did.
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

impl Gateway {
    /// Writes another entry about the same request, naming the approval it claims if it
    /// claims one.
    pub(crate) async fn append(
        &self,
        logged: &Logged,
        claim: Option<RequestId>,
        decision: &Decision,
    ) -> Result<Entry, ServiceError> {
        let mut record = logged.record.clone();
        record.extend(claim.map(approval_named));
        logged.subject.append(&self.pool, &record, decision).await
    }
}
