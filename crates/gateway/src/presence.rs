use std::collections::{HashSet, VecDeque};

use cedar_policy::{Context, Entities, EntityUid, EvalResult};

use crate::DenyReason;

/// Denies unless every root, context entity and entity reachable from them is in the store.
// `in` and `has` are false for an absent entity, with no error, so a forbid can silently miss.
pub(crate) fn require_present(
    entities: &Entities,
    context: &Context,
    roots: impl IntoIterator<Item = EntityUid>,
) -> Result<(), Box<DenyReason>> {
    let mut pending: VecDeque<_> = roots.into_iter().collect();
    for (key, _) in context.clone() {
        let Some(value) = context.get(&key) else {
            return Err(DenyReason::UnreadableValue { name: key }.into());
        };
        collect(&value, &mut pending);
    }

    let mut seen = HashSet::new();
    while let Some(uid) = pending.pop_front() {
        if !seen.insert(uid.clone()) {
            continue;
        }
        let (Some(entity), Some(ancestors)) = (entities.get(&uid), entities.ancestors(&uid)) else {
            return Err(DenyReason::MissingEntity { uid }.into());
        };
        pending.extend(ancestors.cloned());
        for (name, value) in entity.attrs().chain(entity.tags()) {
            let Ok(value) = value else {
                let name = name.to_owned();
                return Err(DenyReason::UnreadableValue { name }.into());
            };
            collect(&value, &mut pending);
        }
    }
    Ok(())
}

fn collect(value: &EvalResult, found: &mut VecDeque<EntityUid>) {
    match value {
        EvalResult::EntityUid(uid) => found.push_back(uid.clone()),
        EvalResult::Set(set) => set.iter().for_each(|item| collect(item, found)),
        EvalResult::Record(record) => record.iter().for_each(|(_, item)| collect(item, found)),
        // No variant below can hold an entity reference.
        EvalResult::Bool(_)
        | EvalResult::Long(_)
        | EvalResult::String(_)
        | EvalResult::ExtensionValue(_) => {}
    }
}
