//! The interface's operations: where each is served and who may use it.

use crate::auth::Person;

/// Which of the interface's two base URLs a listener is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    Agents,
    People,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    /// No token is looked at.
    Anyone,
    Agent,
    AnyRole,
    LeaseHolder,
}

impl Who {
    /// No agent has a token yet, so a caller that is known is a person.
    pub fn allows(self, person: Person) -> bool {
        match self {
            Self::Anyone | Self::AnyRole => true,
            Self::Agent => false,
            Self::LeaseHolder => person == Person::LeaseHolder,
        }
    }
}

/// What the server does for an operation once the caller may use it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handling {
    Published,
    Stop,
    CheckIn,
    Decide,
    NotBuilt,
}

#[derive(Debug, Clone, Copy)]
pub struct Operation {
    /// The interface's `operationId`.
    pub id: &'static str,
    pub method: &'static str,
    pub path: &'static str,
    pub who: Who,
    pub handling: Handling,
}

const fn op(id: &'static str, method: &'static str, path: &'static str, who: Who) -> Operation {
    Operation {
        id,
        method,
        path,
        who,
        handling: Handling::NotBuilt,
    }
}

const fn served(mut operation: Operation, handling: Handling) -> Operation {
    operation.handling = handling;
    operation
}

use Who::{Agent, AnyRole, Anyone, LeaseHolder};

#[rustfmt::skip]
pub const OPERATIONS: [Operation; 26] = [
    op("call", "POST", "/v0/calls", Agent),
    op("readCall", "GET", "/v0/calls/{callId}", Agent),
    op("listKinds", "GET", "/v0/kinds", Anyone),
    served(op("readPublished", "GET", "/v0/published", Anyone), Handling::Published),
    op("readInstance", "GET", "/v0/steward/instance", LeaseHolder),
    op("readLease", "GET", "/v0/steward/lease", LeaseHolder),
    served(op("checkIn", "POST", "/v0/steward/lease/check-in", LeaseHolder), Handling::CheckIn),
    served(op("stop", "POST", "/v0/steward/stop", AnyRole), Handling::Stop),
    op("resume", "POST", "/v0/steward/resume", LeaseHolder),
    op("listRequests", "GET", "/v0/steward/requests", LeaseHolder),
    op("showRequest", "GET", "/v0/steward/requests/{requestId}", LeaseHolder),
    served(
        op("decide", "POST", "/v0/steward/requests/{requestId}/decision", LeaseHolder),
        Handling::Decide,
    ),
    op("listAgents", "GET", "/v0/steward/agents", LeaseHolder),
    op("createRootAgent", "POST", "/v0/steward/agents", LeaseHolder),
    op("readAgent", "GET", "/v0/steward/agents/{agentId}", LeaseHolder),
    op("fundAgent", "POST", "/v0/steward/agents/{agentId}/funding", LeaseHolder),
    op("lowerAllowance", "POST", "/v0/steward/agents/{agentId}/allowance", LeaseHolder),
    op("retireAgent", "POST", "/v0/steward/agents/{agentId}/retirement", LeaseHolder),
    op("issueCredential", "POST", "/v0/steward/agents/{agentId}/credential", LeaseHolder),
    op("readSpendingCap", "GET", "/v0/steward/spending-cap", LeaseHolder),
    op("setSpendingCap", "PUT", "/v0/steward/spending-cap", LeaseHolder),
    op("listForbiddenAttempts", "GET", "/v0/steward/forbidden-attempts", LeaseHolder),
    op("readAuditHead", "GET", "/v0/steward/audit/head", LeaseHolder),
    op("verifyAuditLog", "POST", "/v0/steward/audit/verify", LeaseHolder),
    op("listAuditEntries", "GET", "/v0/steward/audit/entries", LeaseHolder),
    op("readAuditEntry", "GET", "/v0/steward/audit/entries/{sequence}", LeaseHolder),
];

impl Operation {
    fn served_on(&self, base: Base) -> bool {
        if self.path.starts_with("/v0/steward/") {
            base == Base::People
        } else if self.path.starts_with("/v0/calls") {
            base == Base::Agents
        } else {
            true
        }
    }

    fn is_at(&self, path: &str) -> bool {
        let mut given = path.split('/');
        let matched = self.path.split('/').all(|wanted| {
            given.next().is_some_and(|segment| {
                if wanted.starts_with('{') {
                    !segment.is_empty()
                } else {
                    segment == wanted
                }
            })
        });
        matched && given.next().is_none()
    }
}

/// The operation `method` and `path` name on `base`. A path the base URL does not serve and a
/// method the path does not take are alike.
pub fn find(base: Base, method: &str, path: &str) -> Option<&'static Operation> {
    OPERATIONS.iter().find(|operation| {
        operation.method == method && operation.served_on(base) && operation.is_at(path)
    })
}
