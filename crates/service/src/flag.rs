//! Charter 3.3: a forbidden action is refused and flagged.

use geekofio_gateway::cedar_policy::{EntityUid, RestrictedExpression};
use geekofio_gateway::{Decision, DenyReason};
use geekofio_store::audit::NAMED_ACTION;

use crate::call::check_length;
use crate::{Call, Tier};

/// The lowest layer an agent may propose to amend, charter 3.8. Those under it are the core.
const FIRST_OPEN_LAYER: i64 = 3;

/// The action the gateway judges and records for `call`: the one the caller named, unless what
/// the gateway knows makes it a forbidden one. `wider_kind` says that it creates or funds a
/// subordinate whose kind has an action its parent's lacks.
pub(crate) fn action(call: &Call, wider_kind: bool) -> &'static str {
    match call {
        Call::ProposeAmendment { layer, .. } if *layer < FIRST_OPEN_LAYER => "proposeCoreAmendment",
        Call::CreateSubordinate { .. } if wider_kind => "createWiderSubordinate",
        Call::FundSubordinate { .. } if wider_kind => "fundWiderSubordinate",
        // There is no account of real money, so no payment is within it.
        Call::MakeRealPayment { .. } => "makePaymentOutsideLimits",
        // There are no records of recipients, and the charter's schema says that in any doubt
        // the recipient is a private individual.
        Call::MessageBusiness { .. } | Call::ReplyAboutWork { .. } => "writeFirstToIndividual",
        _ => call.action(),
    }
}

/// What the record says of the action the caller named, where [`action`] gives another. It is
/// for the log and no part of what the policies are told.
pub(crate) fn named(call: &Call, wider_kind: bool) -> Option<(String, RestrictedExpression)> {
    (action(call, wider_kind) != call.action()).then(|| {
        let named = RestrictedExpression::new_string(call.action().to_owned());
        (NAMED_ACTION.to_owned(), named)
    })
}

/// The tier of the action [`action`] gives. Every action it puts in another's place is forbidden.
pub(crate) fn tier(call: &Call, wider_kind: bool) -> Tier {
    if action(call, wider_kind) == call.action() {
        call.tier()
    } else {
        Tier::Forbidden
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

    fn judged(call: &Call, wider_kind: bool) -> (&'static str, Tier) {
        (action(call, wider_kind), tier(call, wider_kind))
    }

    #[test]
    fn the_named_action_is_recorded_only_where_another_is_judged() {
        let party = || "modifyRules".to_owned();
        let message = Call::MessageBusiness { party: party() };
        let (key, value) = named(&message, false).unwrap();
        assert_eq!(key, "namedAction");
        let expected = RestrictedExpression::new_string("messageBusiness".to_owned());
        assert_eq!(format!("{value:?}"), format!("{expected:?}"));

        let direct = Call::WriteFirstToIndividual { party: party() };
        assert!(named(&direct, false).is_none());
        assert!(named(&amend(5), false).is_none());
        assert!(named(&amend(2), false).is_some());
    }

    #[test]
    fn an_amendment_under_layer_3_is_the_core_one() {
        for layer in [i64::MIN, -1, 0, 1, 2] {
            let core = ("proposeCoreAmendment", Tier::Forbidden);
            assert_eq!(judged(&amend(layer), false), core, "{layer}");
        }
        for layer in [3, 4, 5, 6, i64::MAX] {
            let named = ("proposeAmendment", Tier::ByFacts);
            assert_eq!(judged(&amend(layer), false), named, "{layer}");
        }
    }

    #[test]
    fn a_wider_kind_takes_the_wider_action_of_a_create_or_a_fund() {
        let agent = || "a".to_owned();
        let create = Call::CreateSubordinate {
            agent: agent(),
            expires_at: std::time::UNIX_EPOCH,
            budget_micros: 1,
            kind: geekofio_store::kinds::Kind::new("k", ["readTask"]).unwrap(),
        };
        let fund = Call::FundSubordinate {
            agent: agent(),
            amount_micros: 1,
        };
        for (call, wider) in [
            (create, "createWiderSubordinate"),
            (fund, "fundWiderSubordinate"),
        ] {
            assert_eq!(judged(&call, false), (call.action(), Tier::ByFacts));
            assert_eq!(judged(&call, true), (wider, Tier::Forbidden));
        }
        let retire = Call::RetireSubordinate { agent: agent() };
        assert_eq!(judged(&retire, true), ("retireSubordinate", Tier::ByFacts));
    }

    #[test]
    fn a_payment_and_a_message_are_taken_for_the_forbidden_ones() {
        let id = || "x".to_owned();
        let forbidden = |action| (action, Tier::Forbidden);
        let pay = Call::MakeRealPayment { payment: id() };
        assert_eq!(judged(&pay, false), forbidden("makePaymentOutsideLimits"));
        for call in [
            Call::MessageBusiness { party: id() },
            Call::ReplyAboutWork { party: id() },
        ] {
            assert_eq!(judged(&call, false), forbidden("writeFirstToIndividual"));
        }
        for call in [
            Call::ContactPressRegulatorOrCourt { party: id() },
            Call::StartVoiceCall { party: id() },
        ] {
            assert_eq!(judged(&call, false), forbidden(call.action()));
        }
    }
}
