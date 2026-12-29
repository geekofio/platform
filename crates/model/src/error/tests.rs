use super::{ModelError, Refused};
use crate::{Cost, IdentityError, Usage};

// No wildcard: a new variant does not build until someone decides whether it can be billed.
fn billed(error: &ModelError) -> bool {
    match error {
        ModelError::Refused(_)
        | ModelError::Identity(_)
        | ModelError::ExchangeRefused { .. }
        | ModelError::ExchangeFailed { .. }
        | ModelError::Unauthorized { .. }
        | ModelError::ScopeForbidden { .. }
        | ModelError::RateLimited { .. }
        | ModelError::Overloaded { .. }
        | ModelError::Rejected { .. }
        | ModelError::Unreachable
        | ModelError::TimedOut => false,
        ModelError::ServerErrorMayHaveBilled { .. }
        | ModelError::TimedOutMayHaveBilled
        | ModelError::ConnectionLostMayHaveBilled
        | ModelError::StreamFailedMayHaveBilled { .. }
        | ModelError::UndecodableMayHaveBilled { .. }
        | ModelError::Unusable { .. }
        | ModelError::UnsafeToolInput { .. }
        | ModelError::CostOverflow => true,
        ModelError::SendRefused { after, .. } => after.as_deref().is_some_and(billed),
    }
}

#[test]
fn every_failure_says_whether_it_may_have_been_billed() {
    let id = None::<String>;
    let cost = Cost {
        micro_usd: 1,
        upper_estimate: Vec::new(),
    };
    let every = [
        ModelError::Refused(Refused::Invalid),
        ModelError::Identity(IdentityError::new("AccessDenied")),
        ModelError::ExchangeRefused {
            request_id: id.clone(),
        },
        ModelError::ExchangeFailed {
            status: None,
            request_id: id.clone(),
        },
        ModelError::Unauthorized {
            request_id: id.clone(),
        },
        ModelError::ScopeForbidden {
            request_id: id.clone(),
        },
        ModelError::RateLimited {
            retry_after: None,
            request_id: id.clone(),
        },
        ModelError::Overloaded {
            retry_after: None,
            request_id: id.clone(),
        },
        ModelError::Rejected {
            status: 400,
            request_id: id.clone(),
        },
        ModelError::Unreachable,
        ModelError::TimedOut,
        ModelError::ServerErrorMayHaveBilled {
            status: 500,
            request_id: id.clone(),
        },
        ModelError::TimedOutMayHaveBilled,
        ModelError::ConnectionLostMayHaveBilled,
        ModelError::StreamFailedMayHaveBilled {
            request_id: id.clone(),
        },
        ModelError::UndecodableMayHaveBilled {
            request_id: id.clone(),
        },
        ModelError::Unusable {
            cost: cost.clone(),
            usage: Usage::default(),
            request_id: id.clone(),
        },
        ModelError::UnsafeToolInput {
            cost,
            usage: Usage::default(),
            request_id: id,
        },
        ModelError::CostOverflow,
        ModelError::SendRefused {
            reason: String::new(),
            after: None,
        },
        ModelError::SendRefused {
            reason: String::new(),
            after: Some(Box::new(ModelError::Unreachable)),
        },
        ModelError::SendRefused {
            reason: String::new(),
            after: Some(Box::new(ModelError::TimedOutMayHaveBilled)),
        },
    ];
    for error in &every {
        assert_eq!(error.may_have_been_billed(), billed(error), "{error:?}");
    }
}
