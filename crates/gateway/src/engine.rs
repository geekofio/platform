use std::collections::{BTreeSet, HashSet};
use std::str::FromStr;
use std::time::SystemTime;

use cedar_policy::{
    Authorizer, Context, Entities, EntityUid, Policy, PolicySet, Request, Schema, ValidationMode,
    Validator,
};

use crate::limits::{check_context, check_entities};
use crate::presence::require_present;
use crate::{Decision, DenyReason, EngineError, PolicySetName, trusted};

/// Everything one decision depends on, apart from the policies and schema.
#[derive(Debug, Clone, Copy)]
pub struct ActionRequest<'a> {
    /// Ordered from the root agent to the acting agent.
    pub chain: &'a [EntityUid],
    pub action: &'a EntityUid,
    pub resource: &'a EntityUid,
    pub context: &'a Context,
    /// Must hold `chain`, `resource`, every entity the policies name and every entity
    /// any of those or `context` lead to, actions aside.
    pub entities: &'a Entities,
    pub now: SystemTime,
    pub lease_expires_at: SystemTime,
}

pub struct Engine {
    schema: Schema,
    permitted: PolicySet,
    autonomous: PolicySet,
    literals: BTreeSet<EntityUid>,
    authorizer: Authorizer,
}

impl Engine {
    /// Takes the schema and both policy sets in Cedar's text syntax.
    pub fn new(schema: &str, permitted: &str, autonomous: &str) -> Result<Self, EngineError> {
        let (schema, warnings) = Schema::from_cedarschema_str(schema)
            .map_err(|error| EngineError::Schema(Box::new(error)))?;
        let warnings: Vec<_> = warnings.collect();
        if !warnings.is_empty() {
            return Err(EngineError::SchemaWarnings { warnings });
        }
        if let Some(name) = trusted::in_schema(&schema) {
            return Err(EngineError::SchemaExtension { name });
        }
        if trusted::nests_too_far(&schema) {
            return Err(EngineError::SchemaNesting);
        }
        let validator = Validator::new(schema.clone());
        let permitted = load(&validator, PolicySetName::Permitted, permitted)?;
        let autonomous = load(&validator, PolicySetName::Autonomous, autonomous)?;
        let literals = entity_literals(&schema, [&permitted, &autonomous]);
        Ok(Self {
            schema,
            permitted,
            autonomous,
            literals,
            authorizer: Authorizer::new(),
        })
    }

    /// Context JSON an agent supplied must have been read by [`crate::context_from_json`].
    /// Cedar runs an extension call while it builds a context, and that cannot be seen here.
    pub fn decide(&self, request: &ActionRequest<'_>) -> Decision {
        self.judge(request)
            .unwrap_or_else(|reason| Decision::Deny(*reason))
    }

    fn judge(&self, request: &ActionRequest<'_>) -> Result<Decision, Box<DenyReason>> {
        // Ahead of everything, so that nothing below or in the log meets an unbounded value.
        check_context(request.context)?;
        check_entities(request.entities)?;
        if request.now >= request.lease_expires_at {
            return Err(DenyReason::LeaseLapsed.into());
        }
        if request.chain.is_empty() {
            return Err(DenyReason::EmptyChain.into());
        }

        // Built up front, so an invalid request is reported ahead of invalid or missing entities.
        let requests = request
            .chain
            .iter()
            .map(|principal| {
                Request::new(
                    principal.clone(),
                    request.action.clone(),
                    request.resource.clone(),
                    request.context.clone(),
                    Some(&self.schema),
                )
                .map(|built| (principal, built))
                .map_err(|error| {
                    Box::new(DenyReason::InvalidRequest {
                        principal: principal.clone(),
                        message: error.to_string(),
                    })
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Rebuilding with the schema checks every entity and adds the action
        // hierarchy, without which a forbid on an action group never matches.
        let entities =
            Entities::from_entities(request.entities.iter().cloned(), Some(&self.schema)).map_err(
                |error| DenyReason::InvalidEntities {
                    message: error.to_string(),
                },
            )?;

        let roots = request
            .chain
            .iter()
            .chain([request.resource])
            .chain(&self.literals);
        require_present(&entities, request.context, roots.cloned())?;

        let mut refused = None;
        let mut autonomous = true;
        // No early exit on a refusal: an evaluation error anywhere outranks it.
        for (principal, cedar_request) in &requests {
            let principal = *principal;
            if !self.allows(
                PolicySetName::Permitted,
                cedar_request,
                principal,
                &entities,
            )? {
                refused.get_or_insert(principal);
            }
            autonomous &= self.allows(
                PolicySetName::Autonomous,
                cedar_request,
                principal,
                &entities,
            )?;
        }

        if let Some(principal) = refused {
            return Err(DenyReason::NotPermitted {
                principal: principal.clone(),
            }
            .into());
        }
        Ok(if autonomous {
            Decision::Allow
        } else {
            Decision::NeedsApproval
        })
    }

    fn allows(
        &self,
        set: PolicySetName,
        request: &Request,
        principal: &EntityUid,
        entities: &Entities,
    ) -> Result<bool, Box<DenyReason>> {
        let policies = match set {
            PolicySetName::Permitted => &self.permitted,
            PolicySetName::Autonomous => &self.autonomous,
        };
        let response = self.authorizer.is_authorized(request, policies, entities);
        let errors: Vec<_> = response.diagnostics().errors().cloned().collect();
        if !errors.is_empty() {
            return Err(DenyReason::EvaluationError {
                set,
                principal: principal.clone(),
                errors,
            }
            .into());
        }
        Ok(response.decision() == cedar_policy::Decision::Allow)
    }
}

/// Every entity the policies name, in a scope or a condition, apart from the schema's actions.
fn entity_literals(schema: &Schema, sets: [&PolicySet; 2]) -> BTreeSet<EntityUid> {
    let actions: HashSet<&EntityUid> = schema.actions().collect();
    sets.into_iter()
        .flat_map(PolicySet::policies)
        .flat_map(Policy::entity_literals)
        .filter(|uid| !actions.contains(uid))
        .collect()
}

fn load(validator: &Validator, set: PolicySetName, source: &str) -> Result<PolicySet, EngineError> {
    let policies = PolicySet::from_str(source).map_err(|error| EngineError::Parse {
        set,
        source: Box::new(error),
    })?;
    if policies.templates().next().is_some() {
        return Err(EngineError::Template { set });
    }
    if let Some(function) = trusted::in_policies(&policies) {
        return Err(EngineError::Extension { set, function });
    }
    let result = validator.validate(&policies, ValidationMode::Strict);
    if !result.validation_passed() {
        return Err(EngineError::Validation {
            set,
            errors: result.validation_errors().cloned().collect(),
        });
    }
    let warnings: Vec<_> = result.validation_warnings().cloned().collect();
    if !warnings.is_empty() {
        return Err(EngineError::Warnings { set, warnings });
    }
    Ok(policies)
}
