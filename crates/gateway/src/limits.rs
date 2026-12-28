//! How big a request's values may be. Cedar and this crate recurse over values, so these
//! checks loop over an explicit stack and run ahead of anything that would not.

use cedar_policy::{Context, Entities, EntityUid};
use cedar_policy_core::ast::{self, Literal, PartialValue, Value, ValueKind};

use crate::DenyReason;

/// The most sets and records one inside another in a context value, an entity attribute or
/// a tag. The context record itself does not count.
pub const MAX_CONTEXT_DEPTH: usize = 32;

/// The most bytes of JSON a context is read from, and the most [`check_context`] counts
/// in one. It counts two for each value, then its names and text, a number's digits and a
/// boolean's word.
// The approval queue's column takes at most 15 bytes for each one counted and 32 besides,
// which at this limit is under its 1 MiB.
pub const MAX_CONTEXT_BYTES: usize = 64 * 1024;

const BYTES_PER_VALUE: usize = 2;

/// Denies a context that is too deep or too large to work on, or holds an extension value.
/// Depth is checked first and size second.
pub fn check_context(context: &Context) -> Result<(), Box<DenyReason>> {
    let record = match context.as_ref() {
        ast::Context::Value(record) => record,
        ast::Context::RestrictedResidual(record) => {
            let name = record.keys().next().map(ToString::to_string);
            let name = name.unwrap_or_default();
            return Err(DenyReason::UnreadableValue { name }.into());
        }
    };
    let mut measure = Measure::default();
    let mut extension = None;
    for (name, value) in record.iter() {
        if measure.add(name, value) {
            extension.get_or_insert(name);
        }
    }
    if measure.depth > MAX_CONTEXT_DEPTH {
        let depth = measure.depth;
        return Err(DenyReason::ContextTooDeep { depth }.into());
    }
    if measure.bytes > MAX_CONTEXT_BYTES {
        let bytes = measure.bytes;
        return Err(DenyReason::ContextTooLarge { bytes }.into());
    }
    if let Some(name) = extension {
        let name = name.to_string();
        return Err(DenyReason::ContextExtension { name }.into());
    }
    Ok(())
}

/// Denies if any attribute or tag is too deep or holds an extension value.
pub(crate) fn check_entities(entities: &Entities) -> Result<(), Box<DenyReason>> {
    for entity in entities.iter() {
        let inner: &ast::Entity = entity.as_ref();
        for (name, value) in inner.attrs().chain(inner.tags()) {
            let PartialValue::Value(value) = value else {
                let name = name.to_string();
                return Err(DenyReason::UnreadableValue { name }.into());
            };
            let mut measure = Measure::default();
            let extension = measure.add(name, value);
            let uid: EntityUid = entity.uid();
            if measure.depth > MAX_CONTEXT_DEPTH {
                let depth = measure.depth;
                return Err(DenyReason::EntityTooDeep { uid, depth }.into());
            }
            if extension {
                let name = name.to_string();
                return Err(DenyReason::EntityExtension { uid, name }.into());
            }
        }
    }
    Ok(())
}

/// What has been seen so far, with `bytes` as [`MAX_CONTEXT_BYTES`] counts them.
#[derive(Default)]
struct Measure {
    depth: usize,
    bytes: usize,
}

impl Measure {
    /// Adds one named value and says whether it holds an extension value.
    fn add(&mut self, name: &str, value: &Value) -> bool {
        let mut extension = false;
        self.bytes = self.bytes.saturating_add(name.len());
        let mut pending = vec![(value, 1)];
        while let Some((value, level)) = pending.pop() {
            let text = match &value.value {
                ValueKind::Lit(Literal::String(text)) => text.len(),
                ValueKind::Lit(Literal::EntityUID(uid)) => {
                    let id: &str = uid.eid().as_ref();
                    uid.entity_type().to_string().len() + id.len()
                }
                ValueKind::Lit(Literal::Bool(true)) => "true".len(),
                ValueKind::Lit(Literal::Bool(false)) => "false".len(),
                ValueKind::Lit(Literal::Long(long)) => long.to_string().len(),
                ValueKind::Set(set) => {
                    self.depth = self.depth.max(level);
                    pending.extend(set.authoritative.iter().map(|item| (item, level + 1)));
                    0
                }
                ValueKind::Record(record) => {
                    self.depth = self.depth.max(level);
                    let names: usize = record.keys().map(|name| name.len()).sum();
                    pending.extend(record.values().map(|item| (item, level + 1)));
                    names
                }
                ValueKind::ExtensionValue(_) => {
                    extension = true;
                    0
                }
            };
            self.bytes = self.bytes.saturating_add(text + BYTES_PER_VALUE);
        }
        extension
    }
}
