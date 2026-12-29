//! Charter 3.3: a forbidden action is refused and flagged.

use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_gateway::{Decision, DenyReason};

use crate::call::check_length;
use crate::{Call, Tier};

/// The answer as the log takes it. A call in the forbidden tier is refused under a code of its
/// own, whatever the reason, and also when the engine did not refuse it.
pub(crate) fn flagged(asker: &EntityUid, call: &Call, decided: Decision) -> Decision {
    if call.tier() != Tier::Forbidden {
        return decided;
    }
    let agent = check_length(asker).ok().map(|()| asker.to_string());
    Decision::Deny(match decided {
        Decision::Deny(reason) => DenyReason::ForbiddenAction {
            agent,
            refusal: Box::new(reason),
        },
        Decision::Allow => DenyReason::ForbiddenPermitted {
            agent,
            needs_approval: false,
        },
        Decision::NeedsApproval => DenyReason::ForbiddenPermitted {
            agent,
            needs_approval: true,
        },
    })
}
