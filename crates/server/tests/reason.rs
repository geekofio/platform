//! The reasons and their statuses are the interface's own list.

mod common;

use common::interface;
use geekofio_server::reason::Reason;

#[test]
fn the_reasons_are_the_interfaces_with_its_statuses() {
    let built: Vec<(String, u16)> = Reason::ALL
        .iter()
        .map(|reason| (reason.name().to_owned(), reason.status()))
        .collect();
    assert_eq!(built, interface::reasons());
}
