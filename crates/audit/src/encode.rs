//! The bytes an entry's hash covers. Integers are big-endian `u64` or `i64`. Every
//! string and collection leads with its length, and every choice leads with a tag.
//! The chain, action, resource and context are encoded as `encode_request` writes them.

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

    let mut out = Encoder(DOMAIN.to_vec());
    out.number(*sequence);
    out.number(*time_micros);
    out.request(chain, action, resource, context);
    match outcome {
        Outcome::Allow => out.tag(0),
        Outcome::NeedsApproval => out.tag(1),
        Outcome::Deny { reason, detail } => {
            out.tag(2);
            out.text(reason.as_str());
            out.text(detail);
        }
        Outcome::Done => out.tag(3),
        Outcome::Failed { reason, detail } => {
            out.tag(4);
            out.text(reason.as_str());
            out.text(detail);
        }
    }
    out.bytes(previous_hash);
    Sha256::digest(&out.0).into()
}

/// `domain`, then the chain, action, resource and context as an entry's hash covers them.
/// Only `domain` differs between two uses, so end it with a NUL and give each use its own.
#[must_use]
pub fn encode_request(
    domain: &[u8],
    chain: &[String],
    action: &str,
    resource: &str,
    context: &BTreeMap<String, ContextValue>,
) -> Vec<u8> {
    let mut out = Encoder(domain.to_vec());
    out.request(chain, action, resource, context);
    out.0
}

struct Encoder(Vec<u8>);

impl Encoder {
    fn bytes(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    fn tag(&mut self, tag: u8) {
        self.0.push(tag);
    }

    fn number(&mut self, number: u64) {
        self.bytes(&number.to_be_bytes());
    }

    fn request(
        &mut self,
        chain: &[String],
        action: &str,
        resource: &str,
        context: &BTreeMap<String, ContextValue>,
    ) {
        self.length(chain.len());
        chain.iter().for_each(|agent| self.text(agent));
        self.text(action);
        self.text(resource);
        self.record(context);
    }

    fn length(&mut self, length: usize) {
        // No Rust target has a `usize` wider than 64 bits.
        self.number(length as u64);
    }

    fn text(&mut self, text: &str) {
        self.length(text.len());
        self.bytes(text.as_bytes());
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
                self.bytes(&value.to_be_bytes());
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
