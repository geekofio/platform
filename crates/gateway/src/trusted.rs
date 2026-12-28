//! What the engine refuses in the schema and policies it is built from.

use cedar_policy::{PolicySet, Schema};
use cedar_policy_core::ast::{self, ExprKind};
use cedar_policy_core::validator::ValidatorSchema;
use cedar_policy_core::validator::types::Type;

// Cedar checks a required attribute of an entity's record twice, so each one inside another
// doubles the time `decide` takes. At 32 that is hours.
pub(crate) const MAX_REQUIRED_NESTING: usize = 8;

/// The name of an extension function the policies call, if any. Cedar has no other way to
/// write an extension value in a policy.
pub(crate) fn in_policies(policies: &PolicySet) -> Option<String> {
    let policies: &ast::PolicySet = policies.as_ref();
    policies.policies().find_map(|policy| {
        let condition = policy.condition();
        condition
            .subexpressions()
            .find_map(|expr| match expr.expr_kind() {
                ExprKind::ExtensionFunctionApp { fn_name, .. } => Some(fn_name.to_string()),
                _ => None,
            })
    })
}

/// The name of an extension type an attribute, a tag or a context has, if any.
pub(crate) fn in_schema(schema: &Schema) -> Option<String> {
    let schema: &ValidatorSchema = schema.as_ref();
    let mut pending: Vec<&Type> = Vec::new();
    for entity in schema.entity_types() {
        pending.extend(entity.attributes().iter().map(|(_, a)| &*a.attr_type));
        pending.extend(entity.tag_type());
    }
    pending.extend(schema.action_ids().filter_map(|action| action.context()));
    while let Some(next) = pending.pop() {
        match next {
            Type::ExtensionType { name } => return Some(name.to_string()),
            Type::Set { element_type } => pending.extend(element_type.as_deref()),
            Type::Record { attrs, .. } => {
                pending.extend(attrs.iter().map(|(_, a)| &*a.attr_type));
            }
            Type::Never | Type::Bool(_) | Type::Long | Type::String | Type::Entity(_) => {}
        }
    }
    None
}

/// Whether an entity's attribute or tag type has more than [`MAX_REQUIRED_NESTING`] required
/// attributes one inside another.
pub(crate) fn nests_too_far(schema: &Schema) -> bool {
    let schema: &ValidatorSchema = schema.as_ref();
    let mut pending: Vec<(&Type, usize)> = Vec::new();
    for entity in schema.entity_types() {
        // The entity's own attributes are checked once.
        pending.extend(entity.attributes().iter().map(|(_, a)| (&*a.attr_type, 0)));
        pending.extend(entity.tag_type().map(|tag| (tag, 0)));
    }
    while let Some((next, required)) = pending.pop() {
        if required > MAX_REQUIRED_NESTING {
            return true;
        }
        match next {
            Type::Set { element_type } => {
                pending.extend(element_type.as_deref().map(|element| (element, required)));
            }
            Type::Record { attrs, .. } => pending.extend(
                attrs
                    .iter()
                    .map(|(_, a)| (&*a.attr_type, required + usize::from(a.is_required))),
            ),
            _ => {}
        }
    }
    false
}
