use geekofio_gateway::cedar_policy::{PolicySet, Schema, ValidationMode, Validator};
use geekofio_gateway::{Engine, EngineError, PolicySetName};

const SCHEMA: &str = r#"
    entity Agent;
    entity Repo;
    action push appliesTo { principal: Agent, resource: Repo };
"#;

const SETS: [PolicySetName; 2] = [PolicySetName::Permitted, PolicySetName::Autonomous];

fn build_with(set: PolicySetName, policies: &str) -> Option<EngineError> {
    let result = match set {
        PolicySetName::Permitted => Engine::new(SCHEMA, policies, ""),
        PolicySetName::Autonomous => Engine::new(SCHEMA, "", policies),
    };
    result.err()
}

#[test]
fn rejects_a_schema_that_does_not_parse() {
    let error = Engine::new("entity", "", "").err();
    assert!(matches!(error, Some(EngineError::Schema(_))), "{error:?}");
}

#[test]
fn rejects_a_schema_that_only_warns() {
    let schema = format!("{SCHEMA} entity Long;");

    let (_, warnings) = Schema::from_cedarschema_str(&schema).unwrap();
    assert!(warnings.count() > 0);

    let error = Engine::new(&schema, "", "").err();
    assert!(
        matches!(&error, Some(EngineError::SchemaWarnings { warnings }) if !warnings.is_empty()),
        "{error:?}"
    );
}

#[test]
fn rejects_a_policy_that_does_not_parse() {
    for expected in SETS {
        let error = build_with(expected, "permit(principal, action");
        assert!(
            matches!(error, Some(EngineError::Parse { set, .. }) if set == expected),
            "{error:?}"
        );
    }
}

#[test]
fn rejects_a_policy_that_does_not_match_the_schema() {
    let policy = "permit(principal, action, resource) when { principal.missing };";
    for expected in SETS {
        let error = build_with(expected, policy);
        assert!(
            matches!(
                &error,
                Some(EngineError::Validation { set, errors }) if *set == expected && !errors.is_empty()
            ),
            "{error:?}"
        );
    }
}

#[test]
fn rejects_a_template() {
    for expected in SETS {
        let error = build_with(
            expected,
            "forbid(principal == ?principal, action, resource);",
        );
        assert!(
            matches!(error, Some(EngineError::Template { set }) if set == expected),
            "{error:?}"
        );
    }
}

#[test]
fn rejects_a_policy_that_only_strict_validation_refuses() {
    let policy =
        "permit(principal, action, resource) when { [principal, resource].contains(principal) };";
    for expected in SETS {
        let error = build_with(expected, policy);
        assert!(
            matches!(error, Some(EngineError::Validation { set, .. }) if set == expected),
            "{error:?}"
        );
    }
}

#[test]
fn rejects_a_policy_that_only_warns() {
    let policy = "forbid(principal, action, resource) when { principal is Repo };";

    let (schema, _) = Schema::from_cedarschema_str(SCHEMA).unwrap();
    let policies: PolicySet = policy.parse().unwrap();
    let result = Validator::new(schema).validate(&policies, ValidationMode::Strict);
    assert_eq!(result.validation_errors().count(), 0);
    assert!(result.validation_warnings().count() > 0);

    for expected in SETS {
        let error = build_with(expected, policy);
        assert!(
            matches!(
                &error,
                Some(EngineError::Warnings { set, warnings }) if *set == expected && !warnings.is_empty()
            ),
            "{error:?}"
        );
    }
}

#[test]
fn names_each_policy_set() {
    assert_eq!(SETS.map(|set| set.to_string()), ["permitted", "autonomous"]);
}
