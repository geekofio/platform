//! A request's digest: SHA-256 of `encode_request` under the approval's own domain, so it
//! covers what an audit entry's hash covers and can never equal one.

use std::collections::BTreeMap;

use geekofio_audit::{ContextValue, encode_request};
use sha2::{Digest, Sha256};

const DOMAIN: &[u8] = b"geekofio.approval.request.v2\0";

/// How many sets and records can sit one inside another in a context.
pub(super) const MAX_DEPTH: usize = geekofio_gateway::MAX_CONTEXT_DEPTH;

/// A request as it is stored.
pub(super) struct Request {
    pub chain: Vec<String>,
    pub action: String,
    pub resource: String,
    pub context: BTreeMap<String, ContextValue>,
}

impl Request {
    pub(super) fn digest(&self) -> [u8; 32] {
        let bytes = encode_request(
            DOMAIN,
            &self.chain,
            &self.action,
            &self.resource,
            &self.context,
        );
        Sha256::digest(bytes).into()
    }
}

/// Whether sets and records nest more than `MAX_DEPTH` deep. It loops, so it can be asked
/// of any depth.
pub(super) fn too_deep(context: &BTreeMap<String, ContextValue>) -> bool {
    let mut pending: Vec<_> = context.values().map(|value| (value, 1)).collect();
    while let Some((value, depth)) = pending.pop() {
        match value {
            ContextValue::Set(_) | ContextValue::Record(_) if depth > MAX_DEPTH => return true,
            ContextValue::Set(items) => pending.extend(items.iter().map(|v| (v, depth + 1))),
            ContextValue::Record(record) => {
                pending.extend(record.values().map(|v| (v, depth + 1)));
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(chain: &[&str], action: &str, resource: &str) -> Request {
        Request {
            chain: chain.iter().map(|&agent| agent.to_owned()).collect(),
            action: action.to_owned(),
            resource: resource.to_owned(),
            context: BTreeMap::new(),
        }
    }

    #[test]
    fn the_digest_is_of_the_documented_bytes() {
        let mut request = request(
            &[r#"A::"root""#, r#"A::"worker""#],
            r#"Action::"publish""#,
            r#"Export::"q3""#,
        );
        let entity = ContextValue::Entity(r#"A::"root""#.to_owned());
        let set = [ContextValue::Long(1), ContextValue::Long(2)];
        request.context = [
            ("b".to_owned(), entity),
            ("a".to_owned(), ContextValue::Set(set.into())),
        ]
        .into();
        // SHA-256 of those bytes, computed with Python's hashlib.
        let expected = "9416107f9b9cba1c91d9988d00e6a70db1ff2be037430c5218b2503e925e4c7a";
        let actual: String = request
            .digest()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn moving_text_between_fields_changes_the_digest() {
        let requests = [
            request(&["ab", "c"], "d", "e"),
            request(&["a", "bc"], "d", "e"),
            request(&["ab"], "cd", "e"),
            request(&["ab", "c"], "de", ""),
            request(&["ab", "c", "d"], "e", ""),
        ];
        let digests: std::collections::HashSet<_> = requests.iter().map(Request::digest).collect();
        assert_eq!(digests.len(), requests.len());
    }
}
