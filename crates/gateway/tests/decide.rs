use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use geekofio_gateway::cedar_policy::{
    Authorizer, Context, Entities, Entity, EntityUid, PolicySet, Request, Schema,
};
use geekofio_gateway::{ActionRequest, Decision, DenyReason, Engine, PolicySetName};

const PERMIT_ALL: &str = "permit(principal, action, resource);";

fn uid(source: &str) -> EntityUid {
    source.parse().unwrap()
}

fn agent(id: &str) -> EntityUid {
    uid(&format!(r#"Agent::"{id}""#))
}

fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

fn entity(uid: EntityUid, parents: &[EntityUid]) -> Entity {
    Entity::new_no_attrs(uid, HashSet::from_iter(parents.iter().cloned()))
}

fn store(entities: impl IntoIterator<Item = Entity>) -> Entities {
    Entities::from_entities(entities, None).unwrap()
}

struct Case {
    chain: Vec<EntityUid>,
    action: EntityUid,
    resource: EntityUid,
    context: Context,
    entities: Entities,
    now: SystemTime,
    lease_expires_at: SystemTime,
}

impl Case {
    fn new(chain: &[&str]) -> Self {
        let chain: Vec<_> = chain.iter().map(|id| agent(id)).collect();
        let resource = uid(r#"Repo::"octo-org/example""#);
        let entities = store(
            chain
                .iter()
                .chain([&resource])
                .map(|uid| entity(uid.clone(), &[])),
        );
        Self {
            chain,
            action: uid(r#"Action::"push""#),
            resource,
            context: Context::empty(),
            entities,
            now: at(100),
            lease_expires_at: at(200),
        }
    }

    fn decide(&self, engine: &Engine) -> Decision {
        engine.decide(&ActionRequest {
            chain: &self.chain,
            action: &self.action,
            resource: &self.resource,
            context: &self.context,
            entities: &self.entities,
            now: self.now,
            lease_expires_at: self.lease_expires_at,
        })
    }
}

const SCHEMA: &str = r#"
    entity Agent;
    entity Repo;
    action push appliesTo { principal: Agent, resource: Repo };
"#;

fn engine(permitted: &str, autonomous: &str) -> Engine {
    Engine::new(SCHEMA, permitted, autonomous).unwrap()
}

fn not_permitted(id: &str) -> Decision {
    Decision::Deny(DenyReason::NotPermitted {
        principal: agent(id),
    })
}

#[test]
fn allows_when_both_sets_permit() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    assert_eq!(Case::new(&["root"]).decide(&engine), Decision::Allow);
}

#[test]
fn needs_approval_when_only_permitted_permits() {
    let engine = engine(PERMIT_ALL, "");
    assert_eq!(
        Case::new(&["root"]).decide(&engine),
        Decision::NeedsApproval
    );
}

#[test]
fn denies_when_neither_set_permits() {
    let engine = engine("", "");
    assert_eq!(Case::new(&["root"]).decide(&engine), not_permitted("root"));
}

#[test]
fn autonomous_alone_does_not_permit() {
    let engine = engine("", PERMIT_ALL);
    assert_eq!(Case::new(&["root"]).decide(&engine), not_permitted("root"));
}

#[test]
fn forbid_overrides_permit() {
    let permitted = r#"
        permit(principal, action, resource);
        forbid(principal == Agent::"root", action, resource);
    "#;
    let engine = engine(permitted, PERMIT_ALL);
    assert_eq!(Case::new(&["root"]).decide(&engine), not_permitted("root"));
}

#[test]
fn forbid_in_autonomous_needs_approval() {
    let autonomous = "permit(principal, action, resource); forbid(principal, action, resource);";
    let engine = engine(PERMIT_ALL, autonomous);
    assert_eq!(
        Case::new(&["root"]).decide(&engine),
        Decision::NeedsApproval
    );
}

const OVERFLOW_SCHEMA: &str = r#"
    entity Agent;
    entity Repo;
    action push appliesTo {
        principal: Agent,
        resource: Repo,
        context: { size: Long }
    };
"#;

const OVERFLOWING_FORBID: &str = r#"
    permit(principal, action, resource);
    forbid(principal, action, resource)
    when { context.size + 9223372036854775807 > 0 };
"#;

fn overflow_case(chain: &[&str]) -> Case {
    let mut case = Case::new(chain);
    case.context = Context::from_json_value(serde_json::json!({ "size": 1 }), None).unwrap();
    case
}

#[test]
fn cedar_skips_an_erroring_forbid_and_allows() {
    let case = overflow_case(&["root"]);
    let request = Request::new(
        case.chain[0].clone(),
        case.action.clone(),
        case.resource.clone(),
        case.context.clone(),
        None,
    )
    .unwrap();
    let policies: PolicySet = OVERFLOWING_FORBID.parse().unwrap();
    let response = Authorizer::new().is_authorized(&request, &policies, &case.entities);

    assert_eq!(
        response.decision(),
        geekofio_gateway::cedar_policy::Decision::Allow
    );
    assert_eq!(response.diagnostics().errors().count(), 1);
}

#[test]
fn evaluation_error_in_either_set_denies() {
    for (failing, permitted, autonomous) in [
        (PolicySetName::Permitted, OVERFLOWING_FORBID, PERMIT_ALL),
        (PolicySetName::Autonomous, PERMIT_ALL, OVERFLOWING_FORBID),
    ] {
        let engine = Engine::new(OVERFLOW_SCHEMA, permitted, autonomous).unwrap();
        match overflow_case(&["root"]).decide(&engine) {
            Decision::Deny(DenyReason::EvaluationError {
                set,
                principal,
                errors,
            }) => {
                assert_eq!(set, failing);
                assert_eq!(principal, agent("root"));
                assert_eq!(errors.len(), 1);
                assert!(errors[0].to_string().contains("overflow"), "{}", errors[0]);
            }
            other => panic!("expected an evaluation error, got {other:?}"),
        }
    }
}

#[test]
fn evaluation_error_outranks_an_earlier_refusal() {
    let permitted = r#"
        permit(principal == Agent::"child", action, resource);
        forbid(principal == Agent::"child", action, resource)
        when { context.size + 9223372036854775807 > 0 };
    "#;
    let engine = Engine::new(OVERFLOW_SCHEMA, permitted, "").unwrap();
    let case = overflow_case(&["root", "child"]);
    assert!(matches!(
        case.decide(&engine),
        Decision::Deny(DenyReason::EvaluationError { .. })
    ));
}

#[test]
fn lapsed_lease_denies_from_the_expiry_instant() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let lapsed = Decision::Deny(DenyReason::LeaseLapsed);
    let mut case = Case::new(&["root"]);

    case.now = case.lease_expires_at - Duration::from_nanos(1000);
    assert_eq!(case.decide(&engine), Decision::Allow);
    case.now = case.lease_expires_at;
    assert_eq!(case.decide(&engine), lapsed);
    case.now = case.lease_expires_at + Duration::from_secs(1);
    assert_eq!(case.decide(&engine), lapsed);
}

#[test]
fn ancestor_that_is_not_permitted_denies_the_child() {
    let permitted = r#"permit(principal == Agent::"child", action, resource);"#;
    let engine = engine(permitted, PERMIT_ALL);
    assert_eq!(Case::new(&["child"]).decide(&engine), Decision::Allow);
    assert_eq!(
        Case::new(&["root", "child"]).decide(&engine),
        not_permitted("root")
    );
}

#[test]
fn ancestor_that_is_not_autonomous_needs_approval() {
    let autonomous = r#"permit(principal == Agent::"child", action, resource);"#;
    let engine = engine(PERMIT_ALL, autonomous);
    assert_eq!(Case::new(&["child"]).decide(&engine), Decision::Allow);
    assert_eq!(
        Case::new(&["root", "child"]).decide(&engine),
        Decision::NeedsApproval
    );
}

#[test]
fn empty_chain_denies() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    assert_eq!(
        Case::new(&[]).decide(&engine),
        Decision::Deny(DenyReason::EmptyChain)
    );
}

#[test]
fn action_outside_the_schema_denies() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let mut case = Case::new(&["root"]);
    case.action = uid(r#"Action::"delete""#);
    assert!(matches!(
        case.decide(&engine),
        Decision::Deny(DenyReason::InvalidRequest { .. })
    ));
}

#[test]
fn context_outside_the_schema_denies() {
    let engine = Engine::new(OVERFLOW_SCHEMA, PERMIT_ALL, PERMIT_ALL).unwrap();
    assert!(matches!(
        Case::new(&["root"]).decide(&engine),
        Decision::Deny(DenyReason::InvalidRequest { .. })
    ));
}

#[test]
fn entity_outside_the_schema_denies() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let mut case = Case::new(&["root"]);
    case.entities = Entities::from_json_value(
        serde_json::json!([{
            "uid": { "type": "Repo", "id": "octo-org/example" },
            "attrs": { "undeclared": true },
            "parents": []
        }]),
        None,
    )
    .unwrap();
    assert!(matches!(
        case.decide(&engine),
        Decision::Deny(DenyReason::InvalidEntities { .. })
    ));
}

#[test]
fn forbid_on_an_action_group_applies_without_caller_supplied_actions() {
    let schema = r#"
        entity Agent;
        entity Repo;
        action write;
        action push in [write] appliesTo { principal: Agent, resource: Repo };
    "#;
    let permitted = r#"
        permit(principal, action, resource);
        forbid(principal, action in Action::"write", resource);
    "#;
    let engine = Engine::new(schema, permitted, PERMIT_ALL).unwrap();
    let mut case = Case::new(&["root"]);
    assert_eq!(case.decide(&engine), not_permitted("root"));

    let (schema, _) = Schema::from_cedarschema_str(schema).unwrap();
    let base = case.entities.clone();
    let actions = schema.action_entities().unwrap();
    case.entities = base
        .clone()
        .add_entities(actions.iter().cloned(), None)
        .unwrap();
    assert_eq!(case.decide(&engine), not_permitted("root"));

    let forged = entity(uid(r#"Action::"push""#), &[]);
    case.entities = base.add_entities([forged], None).unwrap();
    assert!(matches!(
        case.decide(&engine),
        Decision::Deny(DenyReason::InvalidEntities { .. })
    ));
}

const GROUP_SCHEMA: &str = r#"
    entity Group;
    entity Agent in [Group];
    entity Repo;
    action push appliesTo { principal: Agent, resource: Repo };
"#;

const GROUP_FORBID: &str = r#"
    permit(principal, action, resource);
    forbid(principal in Group::"x", action, resource);
"#;

fn group_engine() -> Engine {
    Engine::new(GROUP_SCHEMA, GROUP_FORBID, PERMIT_ALL).unwrap()
}

fn missing(uid: EntityUid) -> Decision {
    Decision::Deny(DenyReason::MissingEntity { uid })
}

#[test]
fn forbid_on_a_group_denies_a_member() {
    let mut case = Case::new(&["root"]);
    case.entities = store([
        entity(agent("root"), &[uid(r#"Group::"x""#)]),
        entity(case.resource.clone(), &[]),
    ]);
    assert_eq!(case.decide(&group_engine()), not_permitted("root"));
}

#[test]
fn missing_principal_denies_where_cedar_would_allow() {
    let mut case = Case::new(&["root"]);
    case.entities = store([entity(case.resource.clone(), &[])]);

    let request = Request::new(
        agent("root"),
        case.action.clone(),
        case.resource.clone(),
        case.context.clone(),
        None,
    )
    .unwrap();
    let policies: PolicySet = GROUP_FORBID.parse().unwrap();
    let response = Authorizer::new().is_authorized(&request, &policies, &case.entities);
    assert_eq!(
        response.decision(),
        geekofio_gateway::cedar_policy::Decision::Allow
    );
    assert_eq!(response.diagnostics().errors().count(), 0);

    assert_eq!(case.decide(&group_engine()), missing(agent("root")));
}

#[test]
fn missing_resource_denies() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let mut case = Case::new(&["root"]);
    case.entities = store([entity(agent("root"), &[])]);
    assert_eq!(case.decide(&engine), missing(case.resource.clone()));
}

#[test]
fn missing_ancestor_in_the_chain_denies() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let mut case = Case::new(&["root", "child"]);
    case.entities = store([
        entity(agent("child"), &[]),
        entity(case.resource.clone(), &[]),
    ]);
    assert_eq!(case.decide(&engine), missing(agent("root")));
}

#[test]
fn autonomous_evaluation_error_on_a_later_principal_denies() {
    let autonomous = r#"
        permit(principal == Agent::"child", action, resource);
        forbid(principal == Agent::"child", action, resource)
        when { context.size + 9223372036854775807 > 0 };
    "#;
    let engine = Engine::new(OVERFLOW_SCHEMA, PERMIT_ALL, autonomous).unwrap();
    match overflow_case(&["root", "child"]).decide(&engine) {
        Decision::Deny(DenyReason::EvaluationError { set, principal, .. }) => {
            assert_eq!(set, PolicySetName::Autonomous);
            assert_eq!(principal, agent("child"));
        }
        other => panic!("expected an evaluation error, got {other:?}"),
    }
}

const ROOT_ONLY: &str = r#"permit(principal == Agent::"root", action, resource);"#;

#[test]
fn child_that_is_not_permitted_denies() {
    let engine = engine(ROOT_ONLY, PERMIT_ALL);
    assert_eq!(
        Case::new(&["root", "child"]).decide(&engine),
        not_permitted("child")
    );
}

#[test]
fn child_that_is_not_autonomous_needs_approval() {
    let engine = engine(PERMIT_ALL, ROOT_ONLY);
    assert_eq!(
        Case::new(&["root", "child"]).decide(&engine),
        Decision::NeedsApproval
    );
}
