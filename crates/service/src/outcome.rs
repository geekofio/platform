//! What a call comes to.

use std::fmt;
use std::time::SystemTime;

use geekofio_audit::Entry;
use geekofio_gateway::DenyReason;
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_store::approval::RequestId;
use geekofio_store::charter::RecordId;
use geekofio_store::stop::StopId;

use crate::recheck::{Holds, charter_and_lease};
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

/// Leave to carry out one call, once. It names the log's entry that permits it.
///
/// It is an upper bound and no more. An executor must ask [`Permit::good_at`] before acting
/// and act only on true, which no stop since the permit's decision survives, nor another
/// record of the charter in force. [`Permit::redeem`] checks neither. A retirement after it issues does not change it, so the agents are read again too. It
/// reserves no money: the balance is checked before it issues and can be spent before it is
/// used.
///
/// Nothing outside this crate can make one:
///
/// ```compile_fail
/// use geekofio_service::{Call, Permit};
///
/// let permit = Permit {
///     agent: r#"Geekofio::Agent::"a""#.parse().unwrap(),
///     call: Call::ReadTask { task: "t".to_owned() },
///     sequence: 0,
///     hash: [0; 32],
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
///     Permit::new(agent, call, entry, todo!())
/// }
/// ```
#[derive(Debug)]
#[must_use]
pub struct Permit {
    agent: EntityUid,
    call: Call,
    sequence: u64,
    hash: [u8; 32],
    valid_until: SystemTime,
    stop: Option<StopId>,
    record: RecordId,
}

impl Permit {
    pub(crate) fn new(agent: EntityUid, call: Call, entry: &Entry, holds: Holds) -> Self {
        Self {
            valid_until: holds.until,
            stop: holds.stop,
            record: holds.record,
            agent,
            call,
            sequence: entry.sequence,
            hash: entry.hash,
        }
    }

    pub fn agent(&self) -> &EntityUid {
        &self.agent
    }

    pub fn call(&self) -> &Call {
        &self.call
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

    /// Whether, as `gateway` reads them now, the charter in force is still the record the
    /// permit was given under and names the gateway's policy files, and then the lease is
    /// current, has seen no stop since the permit's decision, and is from before
    /// [`Permit::valid_until`]. True does not say the agents are still current.
    #[must_use]
    pub async fn good_at(&self, gateway: &Gateway) -> bool {
        let Ok(mut connection) = gateway.pool.acquire().await else {
            return false;
        };
        matches!(
            charter_and_lease(&mut connection, &gateway.policies, self.stop).await,
            Ok((record, lease)) if record == self.record && lease.now < self.valid_until
        )
    }

    /// Uses the permit up, giving who may do what.
    #[must_use]
    pub fn redeem(self) -> (EntityUid, Call) {
        (self.agent, self.call)
    }
}
