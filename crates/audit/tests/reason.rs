use geekofio_audit::{AuditError, ReasonCode};

// A new variant fails to build until it has a place in this walk.
fn after(code: ReasonCode) -> Option<ReasonCode> {
    use ReasonCode::*;
    match code {
        LeaseLapsed => Some(EmptyChain),
        EmptyChain => Some(InvalidRequest),
        InvalidRequest => Some(InvalidEntities),
        InvalidEntities => Some(MissingEntity),
        MissingEntity => Some(UnreadableValue),
        UnreadableValue => Some(EvaluationError),
        EvaluationError => Some(NotPermitted),
        NotPermitted => None,
    }
}

#[test]
fn every_reason_code_reads_back_from_its_string() {
    let codes: Vec<_> =
        std::iter::successors(Some(ReasonCode::LeaseLapsed), |code| after(*code)).collect();
    assert_eq!(codes.len(), 8);
    for code in codes {
        assert_eq!(code.as_str().parse(), Ok(code));
    }
}

#[test]
fn an_unknown_reason_string_is_an_error() {
    for code in [
        "",
        "Lease_Lapsed",
        "lease_lapsed ",
        "not_permitted\0",
        "allow",
    ] {
        assert_eq!(
            code.parse::<ReasonCode>(),
            Err(AuditError::UnknownReasonCode {
                code: code.to_owned()
            })
        );
    }
}
