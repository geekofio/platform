//! Charter 3.3: a forbidden action is refused and flagged.

use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_gateway::{Decision, DenyReason};

use crate::call::check_length;
use crate::{Call, Tier};

/// The lowest layer an agent may propose to amend, charter 3.8. Those under it are the core.
const FIRST_OPEN_LAYER: i64 = 3;

/// The tier a call is treated as: its action's, unless what it asks is forbidden. `wider_kind`
/// says that it creates or funds a subordinate whose kind has an action its parent's lacks.
pub(crate) fn tier(call: &Call, wider_kind: bool) -> Tier {
    match call {
        Call::ProposeAmendment { layer, .. } if *layer < FIRST_OPEN_LAYER => Tier::Forbidden,
        _ if wider_kind => Tier::Forbidden,
        _ => call.tier(),
    }
}

/// The answer as the log takes it. A call in the forbidden tier is refused under a code of its
/// own, whatever the reason, and also when the engine did not refuse it.
pub(crate) fn flagged(asker: &EntityUid, tier: Tier, decided: Decision) -> Decision {
    if tier != Tier::Forbidden {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn amend(layer: i64) -> Call {
        Call::ProposeAmendment {
            amendment: "a".to_owned(),
            layer,
        }
    }

    #[test]
    fn an_amendment_under_layer_3_is_forbidden() {
        for layer in [i64::MIN, -1, 0, 1, 2] {
            assert_eq!(tier(&amend(layer), false), Tier::Forbidden, "{layer}");
        }
        for layer in [3, 4, 5, 6, i64::MAX] {
            assert_eq!(tier(&amend(layer), false), Tier::Approval, "{layer}");
        }
    }

    #[test]
    fn a_wider_kind_is_forbidden_and_any_other_call_keeps_its_tier() {
        let retire = Call::RetireSubordinate {
            agent: "a".to_owned(),
        };
        assert_eq!(tier(&retire, false), Tier::Subordinate);
        assert_eq!(tier(&retire, true), Tier::Forbidden);
    }
}
