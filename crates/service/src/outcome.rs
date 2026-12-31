//! What a call comes to.

use std::fmt;
use std::time::SystemTime;

use geekofio_audit::Entry;
use geekofio_gateway::DenyReason;
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_store::StoreError;
use geekofio_store::approval::RequestId;
use geekofio_store::charter::RecordId;
use geekofio_store::stop::StopId;

use crate::recheck::{Holds, Subordinate, current};
use crate::{Call, Gateway};

/// What was decided and logged.
#[derive(Debug)]
#[must_use]
pub enum Outcome {
    Permitted(Permit),
    /// The steward has to approve it. Ask again with [`crate::Gateway::claim`].
    Held(RequestId),
    Refused(Refusal),
}

/// Why a call was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The log's last entry for the call records this reason.
    Denied(DenyReason),
    /// The log records the policies' answer and then an `unclaimed` entry.
    Approval(ApprovalRefusal),
}

/// Why an approval did not permit its call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalRefusal {
    /// The steward has not decided.
    Pending,
    Refused,
    Expired,
    AlreadyUsed,
    /// A stop came after the request was filed. Ask again with [`crate::Gateway::call`]. A held
    /// create's name is spent, so it is asked under a new one. An ended create that is never
    /// claimed stays proposed until the subordinate's own expiry.
    Ended,
    /// No request with this id is for this agent, this call and the records as they are.
    Unknown,
}

/// As the log's detail words it.
impl fmt::Display for ApprovalRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pending => "pending",
            Self::Refused => "refused",
            Self::Expired => "expired",
            Self::AlreadyUsed => "already used",
            Self::Ended => "ended by a stop",
            Self::Unknown => "unknown",
        })
    }
}

/// Why [`Permit::redeem`] gave no call. The permit is spent all the same.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RedeemRefusal {
    /// No record of the charter is in force that names the gateway's policy files.
    #[error("{0}")]
    Charter(String),
    #[error("another record of the charter is in force")]
    CharterReplaced,
    #[error("the lease has lapsed")]
    LeaseLapsed,
    /// The system is stopped, or was after the permit's decision and has a check-in since.
    #[error("the steward has stopped the system")]
    Stopped,
    #[error("the steward has never checked in")]
    NeverCheckedIn,
    /// The database's clock has reached [`Permit::valid_until`].
    #[error("the permit is past its time")]
    PastValidUntil,
    /// The agent, one above it, or the subordinate the call is about may not be acted for.
    #[error("{0}")]
    Agent(String),
    #[error("{0}")]
    Unreadable(String),
}

impl RedeemRefusal {
    pub(crate) fn unreadable(error: StoreError) -> Self {
        Self::Unreadable(error.to_string())
    }
}

/// Leave to carry out one call, once. It names the log's entry that permits it.
///
/// It is an upper bound and no more. An executor gets the call from [`Permit::redeem`], which
/// checks that the permit still holds. It reserves no money: the balance is checked before it
/// issues and can be spent before it is used.
///
/// Nothing outside this crate can make one:
///
/// ```compile_fail
/// use geekofio_service::{Call, Permit};
///
/// let permit = Permit {
///     agent: r#"Geekofio::Agent::"a""#.parse().unwrap(),
///     call: Call::ReadTask { task: "t".to_owned() },
///     resource: Box::new(r#"Geekofio::Task::"t""#.parse().unwrap()),
///     sequence: 0,
///     hash: [0; 32],
///     valid_until: std::time::SystemTime::UNIX_EPOCH,
///     stop: None,
///     record: todo!(),
/// };
/// ```
///
/// Nor copy one:
///
/// ```compile_fail
/// fn twice(permit: geekofio_service::Permit) -> [geekofio_service::Permit; 2] {
///     [permit.clone(), permit]
/// }
/// ```
///
/// Nor take one from nothing:
///
/// ```compile_fail
/// let permit = geekofio_service::Permit::default();
/// ```
///
/// Nor call its constructor:
///
/// ```compile_fail
/// use geekofio_service::{Call, Permit};
///
/// fn forge(entry: &geekofio_audit::Entry) -> Permit {
///     let agent = r#"Geekofio::Agent::"a""#.parse().unwrap();
///     let call = Call::ReadTask { task: "t".to_owned() };
///     let resource = r#"Geekofio::Task::"t""#.parse().unwrap();
///     Permit::new(agent, call, resource, entry, todo!())
/// }
/// ```
#[must_use]
pub struct Permit {
    agent: EntityUid,
    call: Call,
    /// Boxed to keep [`Outcome`] small.
    resource: Box<EntityUid>,
    sequence: u64,
    hash: [u8; 32],
    valid_until: SystemTime,
    stop: Option<StopId>,
    record: RecordId,
}

/// Leaves the call out, which only [`Permit::redeem`] gives.
impl fmt::Debug for Permit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Permit")
            .field("sequence", &self.sequence)
            .field("agent", &self.agent)
            .finish_non_exhaustive()
    }
}

impl Permit {
    pub(crate) fn new(
        agent: EntityUid,
        call: Call,
        resource: EntityUid,
        entry: &Entry,
        holds: Holds,
    ) -> Self {
        Self {
            valid_until: holds.until,
            stop: holds.stop,
            record: holds.record,
            agent,
            call,
            resource: Box::new(resource),
            sequence: entry.sequence,
            hash: entry.hash,
        }
    }

    /// The sequence number of the decision's log entry.
    #[must_use]
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// The hash of the decision's log entry.
    #[must_use]
    pub fn hash(&self) -> [u8; 32] {
        self.hash
    }

    /// The earlier of the lease's expiry and those of the agents the call depends on, by
    /// the database's clock, as read after the last write.
    #[must_use]
    pub fn valid_until(&self) -> SystemTime {
        self.valid_until
    }

    /// Uses the permit up, giving who may do what if, as `gateway` reads them now:
    ///
    /// - the charter in force is still the record the permit was given under and names the
    ///   gateway's policy files
    /// - the lease is current and has seen no stop since the permit's decision
    /// - the time is before [`Permit::valid_until`]
    /// - the agent and all above it are active, and so is the subordinate the call funds or
    ///   retires. The one it creates is still proposed, so redeem before activating it.
    ///
    /// The agents are read first and the lease last. Nothing that changes after its read is
    /// seen, so act at once. The reads are on a connection of their own, which does not see an
    /// executor's uncommitted writes.
    ///
    /// A refusal undoes nothing: a claim's approval stays used, the `allow` entry stays, and a
    /// proposed subordinate stays proposed with its name spent. Ask again with
    /// [`Gateway::call`].
    pub async fn redeem(self, gateway: &Gateway) -> Result<(EntityUid, Call), RedeemRefusal> {
        let mut connection = gateway
            .pool
            .acquire()
            .await
            .map_err(|error| RedeemRefusal::unreadable(error.into()))?;
        let subordinate = Subordinate::of(&self.call, &self.resource);
        let policies = &gateway.policies;
        let holds = current(
            &mut connection,
            policies,
            &self.agent,
            subordinate,
            self.stop,
        )
        .await?;
        if holds.record != self.record {
            return Err(RedeemRefusal::CharterReplaced);
        }
        if holds.now >= self.valid_until {
            return Err(RedeemRefusal::PastValidUntil);
        }
        Ok((self.agent, self.call))
    }
}
