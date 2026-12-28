//! The bytes of a request, shared between an entry's hash and anything else that must
//! cover the same request.

mod common;

use common::{at, context, record, uid};
use geekofio_audit::{ContextValue, encode_request, record_context};
use geekofio_gateway::Decision;
use serde_json::json;
use sha2::{Digest, Sha256};

fn text(bytes: &mut Vec<u8>, text: &str) {
    bytes.extend((text.len() as u64).to_be_bytes());
    bytes.extend(text.as_bytes());
}

#[test]
fn a_request_has_the_documented_bytes() {
    let context = [("k".to_owned(), ContextValue::Long(-2))].into();

    let mut expected = b"a domain\0".to_vec();
    expected.extend(2_u64.to_be_bytes());
    text(&mut expected, "root");
    text(&mut expected, "child");
    text(&mut expected, "act");
    text(&mut expected, "res");
    expected.extend(1_u64.to_be_bytes());
    text(&mut expected, "k");
    expected.push(1);
    expected.extend((-2_i64).to_be_bytes());

    let chain = ["root".to_owned(), "child".to_owned()];
    assert_eq!(
        encode_request(b"a domain\0", &chain, "act", "res", &context),
        expected
    );
}

#[test]
fn an_entry_hashes_those_bytes() {
    let context = context(json!({ "size": 1, "tags": ["a"] }));
    let first = record(None, at(1), &context, &Decision::Allow).unwrap();
    let entry = record(Some(&first), at(2), &context, &Decision::NeedsApproval).unwrap();

    let chain = [r#"Agent::"root""#, r#"Agent::"child""#].map(|a| uid(a).to_string());
    let request = encode_request(
        b"",
        &chain,
        r#"Action::"push""#,
        r#"Repo::"octo-org/example""#,
        &record_context(&context).unwrap(),
    );
    let mut bytes = b"geekofio.audit.entry.v1\0".to_vec();
    bytes.extend(1_u64.to_be_bytes());
    bytes.extend(2_000_000_u64.to_be_bytes());
    bytes.extend(request);
    bytes.push(1);
    bytes.extend(first.hash);

    assert_eq!(<[u8; 32]>::from(Sha256::digest(bytes)), entry.hash);
}
