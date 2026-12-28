//! The bytes an entry's hash covers. Integers are big-endian `u64` or `i64`. Every
//! string and collection leads with its length, and every choice leads with a tag.

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};

use crate::{ContextValue, Entry, Outcome};

const DOMAIN: &[u8] = b"geekofio.audit.entry.v1\0";

pub(crate) fn hash(entry: &Entry) -> [u8; 32] {
    // Naming every field makes a new one fail the build until it is encoded.
    let Entry {
        sequence,
        time_micros,
        chain,
        action,
        resource,
        context,
        outcome,
        previous_hash,
        hash: _,
    } = entry;

    let mut out = Encoder(Sha256::new());
    out.0.update(DOMAIN);
    out.number(*sequence);
    out.number(*time_micros);
    out.length(chain.len());
    chain.iter().for_each(|agent| out.text(agent));
    out.text(action);
    out.text(resource);
    out.record(context);
    match outcome {
        Outcome::Allow => out.tag(0),
        Outcome::NeedsApproval => out.tag(1),
        Outcome::Deny { reason, detail } => {
            out.tag(2);
            out.text(reason.as_str());
            out.text(detail);
        }
    }
    out.0.update(previous_hash);
    out.0.finalize().into()
}

struct Encoder(Sha256);

impl Encoder {
    fn tag(&mut self, tag: u8) {
        self.0.update([tag]);
    }

    fn number(&mut self, number: u64) {
        self.0.update(number.to_be_bytes());
    }

    fn length(&mut self, length: usize) {
        // No Rust target has a `usize` wider than 64 bits.
        self.number(length as u64);
    }

    fn text(&mut self, text: &str) {
        self.length(text.len());
        self.0.update(text.as_bytes());
    }

    fn record(&mut self, record: &BTreeMap<String, ContextValue>) {
        self.length(record.len());
        for (name, value) in record {
            self.text(name);
            self.value(value);
        }
    }

    fn value(&mut self, value: &ContextValue) {
        match value {
            ContextValue::Bool(value) => {
                self.tag(0);
                self.tag(u8::from(*value));
            }
            ContextValue::Long(value) => {
                self.tag(1);
                self.0.update(value.to_be_bytes());
            }
            ContextValue::String(value) => {
                self.tag(2);
                self.text(value);
            }
            ContextValue::Entity(uid) => {
                self.tag(3);
                self.text(uid);
            }
            ContextValue::Set(items) => {
                self.tag(4);
                self.length(items.len());
                items.iter().for_each(|item| self.value(item));
            }
            ContextValue::Record(record) => {
                self.tag(5);
                self.record(record);
            }
            ContextValue::Extension(value) => {
                self.tag(6);
                self.text(value);
            }
        }
    }
}
