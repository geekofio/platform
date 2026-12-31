//! The policy files the gateway loads, and the one hash that names them.

use sha2::{Digest, Sha256};

const DOMAIN: &[u8] = b"geekofio.policy-files.v1\0";

/// The bytes of each file under the charter's `policies/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyFiles<'a> {
    pub schema: &'a [u8],
    pub permitted: &'a [u8],
    pub autonomous: &'a [u8],
}

impl PolicyFiles<'static> {
    /// The files of the charter checkout this build was compiled from.
    pub const CARRIED: Self = Self {
        schema: include_bytes!("../../../charter/policies/schema.cedarschema"),
        permitted: include_bytes!("../../../charter/policies/permitted.cedar"),
        autonomous: include_bytes!("../../../charter/policies/autonomous.cedar"),
    };
}

impl PolicyFiles<'_> {
    /// The files' names, in the order [`PolicyFiles::sha256`] takes them.
    pub const NAMES: [&'static str; 3] =
        ["schema.cedarschema", "permitted.cedar", "autonomous.cedar"];

    /// SHA-256 over a domain label, then each file's name and bytes, each behind its length as
    /// eight big-endian bytes.
    #[must_use]
    pub fn sha256(&self) -> [u8; 32] {
        let [schema, permitted, autonomous] = Self::NAMES;
        digest(&[
            (schema, self.schema),
            (permitted, self.permitted),
            (autonomous, self.autonomous),
        ])
    }
}

fn digest(files: &[(&str, &[u8])]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(DOMAIN);
    for (name, bytes) in files {
        for part in [name.as_bytes(), bytes] {
            // A usize fits in eight bytes on every target Rust has.
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
    }
    hash.finalize().into()
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;
    use std::path::Path;

    use super::*;

    const FIXTURE: PolicyFiles<'static> = PolicyFiles {
        schema: b"entity A;",
        permitted: b"permit;",
        autonomous: b"forbid;",
    };

    fn hex(bytes: [u8; 32]) -> String {
        bytes.iter().fold(String::new(), |mut hex, byte| {
            write!(hex, "{byte:02x}").unwrap();
            hex
        })
    }

    #[test]
    fn a_fixture_has_the_hash_worked_out_apart_from_this_code() {
        assert_eq!(
            hex(FIXTURE.sha256()),
            "21dad7bfbc7527516d9ccb175e1f60a8db311beedf8f544a0a54c6b223a439cb"
        );
    }

    #[test]
    fn a_change_to_any_file_changes_the_hash() {
        let changed = [
            PolicyFiles {
                schema: b"entity B;",
                ..FIXTURE
            },
            PolicyFiles {
                permitted: b"permit,",
                ..FIXTURE
            },
            PolicyFiles {
                autonomous: b"forbid,",
                ..FIXTURE
            },
        ];
        for files in changed {
            assert_ne!(files.sha256(), FIXTURE.sha256(), "{files:?}");
        }
    }

    #[test]
    fn a_byte_moved_from_one_file_to_the_next_changes_the_hash() {
        let first = PolicyFiles {
            schema: b"entity A",
            permitted: b";permit;",
            ..FIXTURE
        };
        let second = PolicyFiles {
            permitted: b"permit",
            autonomous: b";forbid;",
            ..FIXTURE
        };
        assert_ne!(first.sha256(), FIXTURE.sha256());
        assert_ne!(second.sha256(), FIXTURE.sha256());
    }

    #[test]
    fn a_name_and_the_order_are_part_of_the_hash() {
        let as_is: [(&str, &[u8]); 2] = [("a", b"1"), ("b", b"2")];
        for other in [
            [("c", &b"1"[..]), ("b", b"2")],
            [("b", b"2"), ("a", b"1")],
            // The same run of name and bytes, split elsewhere.
            [("a1", b""), ("b", b"2")],
        ] {
            assert_ne!(digest(&other), digest(&as_is), "{other:?}");
        }
    }

    #[test]
    fn the_carried_files_are_the_charters_under_the_names_hashed() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../charter/policies");
        let carried = PolicyFiles::CARRIED;
        let each = [carried.schema, carried.permitted, carried.autonomous];
        for (name, bytes) in PolicyFiles::NAMES.iter().zip(each) {
            assert_eq!(
                std::fs::read(directory.join(name)).unwrap(),
                bytes,
                "{name}"
            );
        }
    }
}
