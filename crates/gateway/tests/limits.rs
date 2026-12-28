//! What is too deep or too large is denied before anything recurses over it.

mod common;
#[path = "common/deep.rs"]
mod deep;

use common::*;
use deep::{SHAPES, Shape};
use geekofio_gateway::cedar_policy::{
    Context, Entities, Entity, RestrictedExpression as Expression,
};
use geekofio_gateway::{
    Decision, DenyReason, Engine, EngineError, MAX_CONTEXT_BYTES, MAX_CONTEXT_DEPTH, check_context,
    context_from_json,
};
use serde_json::json;

const LIMIT: usize = MAX_CONTEXT_DEPTH;
const KEY: &str = "$serde_json::private::RawValue";

fn typed_engine(repo: &str, context: &str) -> Engine {
    let schema = format!(
        "entity Agent; entity Repo {repo};
         action push appliesTo {{ principal: Agent, resource: Repo, context: {{ {context} }} }};"
    );
    Engine::new(&schema, PERMIT_ALL, PERMIT_ALL).unwrap()
}

fn deny(reason: DenyReason) -> Decision {
    Decision::Deny(reason)
}

fn too_deep(depth: usize) -> DenyReason {
    DenyReason::ContextTooDeep { depth }
}

fn refusal(json: &str) -> DenyReason {
    *context_from_json(json.as_bytes()).unwrap_err()
}

/// Entities where the resource has one attribute or tag, parsed without a schema.
fn with_value(case: &mut Case, place: &str, value: &str) {
    let other = match place {
        "attrs" => "tags",
        _ => "attrs",
    };
    let resource = format!(
        r#"{{"uid":{{"type":"Repo","id":"octo-org/example"}},"parents":[],
             "{other}":{{}},"{place}":{{"v":{value}}}}}"#
    );
    let agent = r#"{"uid":{"type":"Agent","id":"a"},"parents":[],"attrs":{}}"#;
    case.entities = Entities::from_json_str(&format!("[{agent},{resource}]"), None).unwrap();
}

#[test]
fn the_limits_are_32_levels_and_64_kib() {
    assert_eq!((MAX_CONTEXT_DEPTH, MAX_CONTEXT_BYTES), (32, 65_536));
}

#[test]
fn every_kind_of_json_value_is_read_as_sent() {
    let json = r#"{"yes":true,"no":false,"least":-9223372036854775808,"most":9223372036854775807,
        "text":"a\u0000b","set":[1,2],"record":{"a":{}}}"#;
    let parsed = context_from_json(json.as_bytes()).unwrap();
    let value: serde_json::Value = serde_json::from_str(json).unwrap();
    let expected = Context::from_json_value(value, None).unwrap();
    assert_eq!(parsed, expected);
}

#[test]
fn a_context_at_the_limit_is_decided_and_one_past_it_is_denied() {
    for shape in SHAPES {
        for (depth, expected) in [
            (LIMIT, Decision::Allow),
            (LIMIT + 1, deny(too_deep(LIMIT + 1))),
        ] {
            let engine = typed_engine("", &format!("v: {}", shape.ty(depth)));
            let json = format!(r#"{{"v":{}}}"#, shape.json(depth));
            let mut case = Case::new(&["a"]);
            case.context = Context::from_json_str(&json, None).unwrap();
            assert_eq!(case.decide(&engine), expected, "{shape:?} {depth}");

            let parsed = context_from_json(json.as_bytes());
            assert_eq!(
                parsed.map(|context| context == case.context),
                match depth > LIMIT {
                    true => Err(Box::new(too_deep(depth))),
                    false => Ok(true),
                },
                "{shape:?} {depth}"
            );
        }
    }
}

#[test]
fn entity_attributes_and_tags_have_the_same_limit() {
    for shape in SHAPES {
        for depth in [LIMIT, LIMIT + 1] {
            let ty = shape.optional_ty(depth);
            for (place, repo) in [
                ("attrs", format!("{{ v: {ty} }}")),
                ("tags", format!("tags {ty}")),
            ] {
                let engine = typed_engine(&repo, "");
                let mut case = Case::new(&["a"]);
                with_value(&mut case, place, &shape.json(depth));
                let expected = match depth > LIMIT {
                    true => deny(DenyReason::EntityTooDeep {
                        uid: case.resource.clone(),
                        depth,
                    }),
                    false => Decision::Allow,
                };
                assert_eq!(case.decide(&engine), expected, "{shape:?} {place} {depth}");
            }
        }
    }
}

// Cedar doubles its work at each required attribute, so the engine takes only a few.
#[test]
fn an_entity_type_with_required_attributes_nested_too_far_is_refused() {
    let build = |repo: String| {
        let schema = format!(
            "entity Agent; entity Repo {repo};
             action push appliesTo {{ principal: Agent, resource: Repo }};"
        );
        Engine::new(&schema, PERMIT_ALL, PERMIT_ALL).map(drop)
    };
    // The entity's own attribute `v` is not one of the nested ones.
    let records = |depth| Shape::Records.ty(depth);
    let sets = |depth| format!("Set<{}>", Shape::Records.ty(depth));
    for ty in [&records as &dyn Fn(usize) -> String, &sets] {
        for place in [|ty| format!("{{ v: {ty} }}"), |ty| format!("tags {ty}")] {
            assert!(build(place(ty(8))).is_ok());
            assert!(matches!(
                build(place(ty(9))),
                Err(EngineError::SchemaNesting)
            ));
        }
    }
    assert!(build(format!("{{ v: {} }}", Shape::Records.optional_ty(40))).is_ok());

    // At the most it takes, a decision is still quick.
    let engine = typed_engine(&format!("{{ v: {} }}", records(8)), "");
    let mut case = Case::new(&["a"]);
    with_value(&mut case, "attrs", &Shape::Records.json(8));
    assert_eq!(case.decide(&engine), Decision::Allow);
}

#[test]
fn entity_escapes_in_the_deepest_value_do_not_count() {
    let who = r#"{"__entity":{"type":"Agent","id":"a"}}"#;
    let nest = |depth| format!(r#"{{"v":{}{who}{}}}"#, "[".repeat(depth), "]".repeat(depth));
    let context = context_from_json(nest(LIMIT).as_bytes()).unwrap();
    assert_eq!(check_context(&context), Ok(()));
    // Past the limit the scan counts the escape's own two objects.
    assert_eq!(refusal(&nest(LIMIT + 1)), too_deep(LIMIT + 3));
}

#[test]
fn brackets_inside_strings_are_not_nesting() {
    for text in ["[[[[", r#"\"[[[["#, r#"\\"#, r#"\\\"{{{{"#] {
        let json = format!(r#"{{"s":"{}{text}"}}"#, "[".repeat(100));
        assert!(context_from_json(json.as_bytes()).is_ok(), "{json}");
    }
    // An escaped quote does not end its string.
    let json = format!(r#"{{"s":"\"{}"}}"#, "[".repeat(100));
    assert!(context_from_json(json.as_bytes()).is_ok(), "{json}");
    // A string that ends in a backslash does not hide what follows it.
    let json = format!(r#"{{"s":"\\","v":{}{}}}"#, "[".repeat(100), "]".repeat(100));
    assert_eq!(refusal(&json), too_deep(100));
}

#[test]
fn closed_values_side_by_side_do_not_add_up() {
    let many = vec!["[[]]"; 100].join(",");
    let json = format!(r#"{{"v":[{many}]}}"#);
    assert!(context_from_json(json.as_bytes()).is_ok());
}

/// A thread with the stack a test or a Tokio worker gets.
fn on_a_small_stack<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new().stack_size(2 << 20);
        thread.spawn_scoped(scope, work).unwrap().join().unwrap()
    })
}

#[test]
fn a_hundred_thousand_levels_of_json_are_refused_on_a_small_stack() {
    for shape in SHAPES {
        let json = format!(r#"{{"v":{}}}"#, shape.json(100_000));
        let bytes = json.len();
        assert_eq!(
            on_a_small_stack(|| refusal(&json)),
            DenyReason::ContextTooLarge { bytes }
        );
    }
}

#[test]
fn json_as_deep_as_the_size_limit_allows_is_refused_on_a_small_stack() {
    let depth = 30_000;
    let json = format!(r#"{{"v":{}}}"#, Shape::Sets.json(depth));
    assert!(json.len() <= MAX_CONTEXT_BYTES);
    assert_eq!(on_a_small_stack(|| refusal(&json)), too_deep(depth));
}

#[test]
fn a_body_past_the_size_limit_is_refused_for_its_length_however_deep() {
    let padded = |length: usize| {
        let json = format!(r#"{{"v":{}}}"#, Shape::Sets.json(100));
        format!("{json}{}", " ".repeat(length - json.len()))
    };
    assert_eq!(refusal(&padded(MAX_CONTEXT_BYTES)), too_deep(100));
    let bytes = MAX_CONTEXT_BYTES + 1;
    assert_eq!(
        refusal(&padded(bytes)),
        DenyReason::ContextTooLarge { bytes }
    );
}

fn nested(shape: Shape, depth: usize) -> Expression {
    (0..depth).fold(Expression::new_long(1), |inner, level| match shape {
        Shape::Records => Expression::new_record([("a".to_owned(), inner)]).unwrap(),
        Shape::Mixed if level.is_multiple_of(2) => {
            Expression::new_record([("a".to_owned(), inner)]).unwrap()
        }
        _ => Expression::new_set([inner]),
    })
}

// Building and dropping such a value recurses, so both happen on a large stack and only the
// decision on a small one. Cedar takes time in the square of the depth to build one.
#[test]
fn a_built_value_a_thousand_deep_is_denied_on_a_small_stack() {
    let depth = 1_000;
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    std::thread::scope(|scope| {
        let large = std::thread::Builder::new().stack_size(256 << 20);
        let work = || {
            for shape in SHAPES {
                let mut case = Case::new(&["a"]);
                case.context =
                    Context::from_pairs([("v".to_owned(), nested(shape, depth))]).unwrap();
                let decision = on_a_small_stack(|| case.decide(&engine));
                assert_eq!(decision, deny(too_deep(depth)), "{shape:?}");

                case.context = Context::empty();
                let attrs = [("v".to_owned(), nested(shape, depth))];
                let resource = Entity::new(
                    case.resource.clone(),
                    attrs.into_iter().collect(),
                    Default::default(),
                )
                .unwrap();
                case.entities = store([entity(agent("a"), &[]), resource]);
                let decision = on_a_small_stack(|| case.decide(&engine));
                let uid = case.resource.clone();
                assert_eq!(
                    decision,
                    deny(DenyReason::EntityTooDeep { uid, depth }),
                    "{shape:?}"
                );
            }
        };
        large.spawn_scoped(scope, work).unwrap().join().unwrap();
    });
}

#[test]
fn an_entity_refusal_is_reported_ahead_of_a_lapsed_lease() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let ip = r#"{"__extn":{"fn":"ip","arg":"::1"}}"#.to_owned();
    for (value, deep) in [(Shape::Sets.json(LIMIT + 1), true), (ip, false)] {
        let mut case = Case::new(&["a"]);
        case.lease_expires_at = case.now;
        with_value(&mut case, "attrs", &value);
        let uid = case.resource.clone();
        let expected = match deep {
            true => DenyReason::EntityTooDeep {
                uid,
                depth: LIMIT + 1,
            },
            false => DenyReason::EntityExtension {
                uid,
                name: "v".to_owned(),
            },
        };
        assert_eq!(case.decide(&engine), deny(expected));
    }
}

#[test]
fn a_limit_is_reported_ahead_of_a_lapsed_lease() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let mut case = Case::new(&[]);
    case.lease_expires_at = case.now;
    let json = json!({ "v": "x".repeat(MAX_CONTEXT_BYTES) });
    case.context = Context::from_json_value(json, None).unwrap();
    let bytes = MAX_CONTEXT_BYTES + 3;
    assert_eq!(
        case.decide(&engine),
        deny(DenyReason::ContextTooLarge { bytes })
    );
    case.context = Context::empty();
    assert_eq!(case.decide(&engine), deny(DenyReason::LeaseLapsed));
}

#[test]
fn depth_is_reported_ahead_of_size() {
    let long = "x".repeat(MAX_CONTEXT_BYTES);
    let json = format!(r#"{{"s":"{long}","v":{}}}"#, Shape::Sets.json(LIMIT + 1));
    let context = Context::from_json_str(&json, None).unwrap();
    assert_eq!(*check_context(&context).unwrap_err(), too_deep(LIMIT + 1));
}

#[test]
fn every_part_of_a_built_context_counts_towards_its_size() {
    // Two for each value, then names, text, digits and words. `r` and its record are 3,
    // `key` and its set 5, the numbers 4 and 22, the booleans 6 and 7, the entity with its
    // type `A` and id `bb` 5, and `p` 3 before its text.
    let context = |pad: usize| {
        let who = json!({ "__entity": { "type": "A", "id": "bb" } });
        let key = json!([-1, i64::MIN, true, false, who]);
        let value = json!({ "r": { "key": key }, "p": "x".repeat(pad) });
        Context::from_json_value(value, None).unwrap()
    };
    let rest = 55;
    assert_eq!(check_context(&context(MAX_CONTEXT_BYTES - rest)), Ok(()));
    let bytes = MAX_CONTEXT_BYTES + 1;
    assert_eq!(
        check_context(&context(bytes - rest)),
        Err(Box::new(DenyReason::ContextTooLarge { bytes }))
    );
}

#[test]
fn json_at_the_size_limit_is_read_and_one_byte_past_it_is_refused() {
    let padded = |length: usize| format!("{{}}{}", " ".repeat(length - 2));
    assert!(context_from_json(padded(MAX_CONTEXT_BYTES).as_bytes()).is_ok());
    let bytes = MAX_CONTEXT_BYTES + 1;
    assert_eq!(
        refusal(&padded(bytes)),
        DenyReason::ContextTooLarge { bytes }
    );
}

// Each number takes about 6 bytes of JSON and counts 7, so only the count refuses these.
#[test]
fn json_under_the_size_limit_that_counts_over_it_is_refused() {
    // `v` and its set count 3.
    let numbers = |count: usize| {
        let numbers: Vec<_> = (10_000..10_000 + count).map(|n| n.to_string()).collect();
        format!(r#"{{"v":[{}]}}"#, numbers.join(","))
    };
    assert!(context_from_json(numbers(9_361).as_bytes()).is_ok());
    let json = numbers(9_362);
    assert!(json.len() < MAX_CONTEXT_BYTES);
    let bytes = MAX_CONTEXT_BYTES + 1;
    assert_eq!(refusal(&json), DenyReason::ContextTooLarge { bytes });
}

#[test]
fn a_reserved_key_is_kept_as_any_other_key_is() {
    // Cedar's own reader of text takes the string for the context.
    let hidden = format!(r#"{{"{KEY}":"{{\"amount\":1}}"}}"#);
    let swapped = Context::from_json_str(&hidden, None).unwrap();
    assert!(swapped.get("amount").is_some());

    for key in [KEY, "an ordinary key"] {
        let inner = r#""{\"amount\":1}""#;
        for json in [
            format!(r#"{{"{key}":{inner}}}"#),
            format!(r#"{{"{key}":{inner},"b":2,"cc":3}}"#),
            format!(r#"{{"b":2,"{key}":{inner}}}"#),
            format!(r#"{{"a":[{{"n":{{"{key}":{inner}}}}}]}}"#),
        ] {
            let context = context_from_json(json.as_bytes()).expect(&json);
            let expected = Context::from_json_value(
                serde_json::from_str::<serde_json::Value>(&json.replace(KEY, "stand in")).unwrap(),
                None,
            )
            .unwrap();
            // Read back with a name no parser treats apart, and compared whatever the order.
            let sent = |context: &Context| {
                let text = context.to_json_value().unwrap().to_string();
                serde_json::from_str::<serde_json::Value>(&text.replace(KEY, "stand in")).unwrap()
            };
            assert_eq!(sent(&context), sent(&expected), "{json}");
        }
    }
}

#[test]
fn json_that_is_not_a_context_is_refused() {
    for json in [
        "",
        "{",
        "{} {}",
        "[]",
        "1",
        r#"{"a":null}"#,
        r#"{"a":1.5}"#,
        r#"{"a":9223372036854775808}"#,
        r#"{"a":1,"a":2}"#,
        r#"{"a":{"b":1,"b":1}}"#,
        "\u{feff}{}",
    ] {
        let reason = refusal(json);
        assert!(
            matches!(reason, DenyReason::InvalidContext { .. }),
            "{json:?}: {reason:?}"
        );
    }
    for json in [r#"{"a":null}"#, r#"{"a":1.5}"#] {
        let DenyReason::InvalidContext { message } = refusal(json) else {
            panic!("{json} was not refused as JSON");
        };
        assert!(message.contains("no null and no fraction"), "{message}");
    }
    let kept = context_from_json(br#"{"a":{"b":1},"b":9223372036854775807}"#).unwrap();
    assert!(kept.get("a").is_some() && kept.get("b").is_some());
}

#[test]
fn a_long_chain_of_groups_is_walked_on_a_small_stack() {
    let schema = r#"
        entity Group in [Group];
        entity Agent in [Group];
        entity Repo;
        action push appliesTo { principal: Agent, resource: Repo };
    "#;
    let length = 500;
    let group = |index: usize| uid(&format!(r#"Group::"{index}""#));
    let forbid = format!(
        r#"{PERMIT_ALL} forbid(principal in Group::"{}", action, resource);"#,
        length - 1
    );
    let engine = Engine::new(schema, &forbid, PERMIT_ALL).unwrap();

    let decision = on_a_small_stack(|| {
        let mut case = Case::new(&["a"]);
        let mut entities = vec![
            entity(agent("a"), &[group(0)]),
            entity(case.resource.clone(), &[]),
        ];
        entities.extend((0..length - 1).map(|i| entity(group(i), &[group(i + 1)])));
        entities.push(entity(group(length - 1), &[]));
        case.entities = store(entities);
        case.decide(&engine)
    });

    assert_eq!(decision, not_permitted("a"));
}

#[test]
fn an_entity_escape_takes_a_type_an_id_and_nothing_else() {
    let who = r#"{"type":"Agent","id":"a"}"#;
    for escape in [
        r#"{"__entity":{"type":"Agent","id":"a","amount":5}}"#.to_owned(),
        r#"{"__entity":{"type":"Agent"}}"#.to_owned(),
        r#"{"__entity":{"type":"Agent","name":"a"}}"#.to_owned(),
        r#"{"__entity":{"type":1,"id":"a"}}"#.to_owned(),
        r#"{"__entity":{"type":"Agent","id":1}}"#.to_owned(),
        r#"{"__entity":"Agent"}"#.to_owned(),
        format!(r#"{{"__entity":{who},"amount":5}}"#),
    ] {
        for json in [
            format!(r#"{{"who":{escape}}}"#),
            format!(r#"{{"who":[{{"a":{escape}}}]}}"#),
        ] {
            let DenyReason::InvalidContext { message } = refusal(&json) else {
                panic!("{json} was not refused for its escape");
            };
            assert!(message.contains("`__entity`"), "{message}");
            assert!(message.contains("`who`"), "{message}");
        }
    }
    // The context's own keys are held to it too.
    assert!(matches!(
        refusal(&format!(r#"{{"__entity":{who}}}"#)),
        DenyReason::InvalidContext { .. }
    ));
    let json = format!(r#"{{"who":{{"__entity":{who}}}}}"#);
    let context = context_from_json(json.as_bytes()).unwrap();
    assert!(context.get("who").is_some());
}
