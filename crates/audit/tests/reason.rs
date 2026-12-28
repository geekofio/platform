#[path = "common/reasons.rs"]
mod reasons;

use geekofio_audit::{AuditError, ReasonCode};

#[test]
fn every_reason_code_reads_back_from_its_string() {
    for &code in reasons::ALL {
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
