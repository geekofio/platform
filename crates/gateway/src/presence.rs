use std::collections::{HashSet, VecDeque};

use cedar_policy::{Entities, EntityUid};

use crate::DenyReason;

/// Denies unless every root and each of its ancestors is in the store.
// `in` and `has` are false for an absent entity, with no error, so a forbid can silently miss.
pub(crate) fn require_present(
    entities: &Entities,
    roots: impl IntoIterator<Item = EntityUid>,
) -> Result<(), Box<DenyReason>> {
    let mut pending: VecDeque<_> = roots.into_iter().collect();
    let mut seen = HashSet::new();
    while let Some(uid) = pending.pop_front() {
        if !seen.insert(uid.clone()) {
            continue;
        }
        let Some(ancestors) = entities.ancestors(&uid) else {
            return Err(DenyReason::MissingEntity { uid }.into());
        };
        pending.extend(ancestors.cloned());
    }
    Ok(())
}
