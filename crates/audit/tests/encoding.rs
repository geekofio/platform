mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::{at, context, record};
use geekofio_audit::{ContextValue, Entry, Outcome, ReasonCode};
use geekofio_gateway::Decision;
use geekofio_gateway::cedar_policy::{Context, RestrictedExpression};
use serde_json::json;

fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn owned(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn named<const N: usize>(pairs: [(&str, ContextValue); N]) -> BTreeMap<String, ContextValue> {
    pairs.map(|(name, value)| (name.to_owned(), value)).into()
}

fn string(value: &str) -> ContextValue {
    ContextValue::String(value.to_owned())
}

fn set<const N: usize>(items: [ContextValue; N]) -> ContextValue {
    ContextValue::Set(items.into())
}

fn plain(outcome: Outcome) -> Entry {
    Entry {
        sequence: 0,
        time_micros: 100_000_000,
        chain: owned(&[r#"Agent::"root""#]),
        action: r#"Action::"push""#.to_owned(),
        resource: r#"Repo::"octo-org/example""#.to_owned(),
        context: BTreeMap::new(),
        outcome,
        previous_hash: [0; 32],
        hash: [0; 32],
    }
}

// The expected hashes come from a separate implementation of the encoding.
#[test]
fn known_answers() {
    let root = r#"Agent::"root""#;
    let mut full = plain(Outcome::Deny {
        reason: ReasonCode::NotPermitted,
        detail: root.to_owned(),
    });
    full.sequence = 1;
    full.time_micros = 1_700_000_000_123_456;
    full.chain = owned(&[root, r#"Agent::"child""#]);
    full.context = named([
        ("bool", ContextValue::Bool(true)),
        ("off", ContextValue::Bool(false)),
        ("long", ContextValue::Long(-2)),
        ("text", string("é")),
        ("entity", ContextValue::Entity(root.to_owned())),
        ("set", set([ContextValue::Long(1), ContextValue::Long(2)])),
        (
            "record",
            ContextValue::Record(named([("inner", string("v"))])),
        ),
        (
            "ip",
            ContextValue::Extension(r#"ip("10.0.0.1")"#.to_owned()),
        ),
    ]);
    full.previous_hash = [7; 32];

    assert_eq!(
        hex(full.computed_hash()),
        "118875861eff95327193864cd10c9e28c5e8ad20a7988b570225957b6b7daf33"
    );
    assert_eq!(
        hex(plain(Outcome::Allow).computed_hash()),
        "b7c68f20a5d1e179d9fa5fb9aee8d5f409cd8ab6d527a5348f521aca9eba9eea"
    );
    assert_eq!(
        hex(plain(Outcome::NeedsApproval).computed_hash()),
        "9e04b89994417754c583460326da9c5a38cb8c0dc2893bb91b53c7b1fed78330"
    );
}

fn failed(reason: ReasonCode) -> Outcome {
    Outcome::Failed {
        reason,
        detail: r#"Agent::"root""#.to_owned(),
    }
}

#[test]
fn what_became_of_an_action_has_known_answers() {
    assert_eq!(
        hex(plain(Outcome::Done).computed_hash()),
        "7087c74849628f3df2ae157ef8b738a7b81fd68ba2d9b4c8439c5b1e1ff9ae65"
    );
    assert_eq!(
        hex(plain(failed(ReasonCode::EffectFailed)).computed_hash()),
        "4e779dff248b090c16478d197cbffc24d60d68a0bf9577a958c633c4b541796f"
    );
    let bare = plain(Outcome::Failed {
        reason: ReasonCode::EffectFailed,
        detail: String::new(),
    });
    assert_eq!(
        hex(bare.computed_hash()),
        "528e6e90331a80c99eb2a9879fc9e2d5e0a92ec8a4e26e5004fec5eb65d35915"
    );
    let mut naming = plain(Outcome::Done);
    naming.context = named([
        ("completesSequence", ContextValue::Long(7)),
        ("completesHash", string(&"ab".repeat(32))),
    ]);
    assert_eq!(
        hex(naming.computed_hash()),
        "8d904ee0620613b50acf0e255f2f84c18714805cc483831c155aa76fc96085f9"
    );
}

#[test]
fn a_failure_is_not_a_denial_with_the_same_words() {
    let denied = plain(Outcome::Deny {
        reason: ReasonCode::EffectFailed,
        detail: r#"Agent::"root""#.to_owned(),
    });
    assert_ne!(
        plain(failed(ReasonCode::EffectFailed)).computed_hash(),
        denied.computed_hash()
    );
}

#[test]
fn the_stored_hash_is_not_hashed() {
    let mut entry = plain(Outcome::Allow);
    let before = entry.computed_hash();
    entry.hash = [9; 32];
    assert_eq!(entry.computed_hash(), before);
}

fn differ(left: impl Fn(&mut Entry), right: impl Fn(&mut Entry)) {
    let (mut first, mut second) = (plain(Outcome::Allow), plain(Outcome::Allow));
    left(&mut first);
    right(&mut second);
    assert_ne!(first, second);
    assert_ne!(first.computed_hash(), second.computed_hash());
}

#[test]
fn text_cannot_move_between_neighbouring_fields() {
    differ(
        |entry| entry.chain = owned(&["ab", "c"]),
        |entry| entry.chain = owned(&["a", "bc"]),
    );
    differ(
        |entry| {
            entry.chain = owned(&["a", "b"]);
            entry.action = "c".to_owned();
        },
        |entry| {
            entry.chain = owned(&["a"]);
            entry.action = "bc".to_owned();
        },
    );
    differ(
        |entry| {
            entry.action = "ab".to_owned();
            entry.resource = "c".to_owned();
        },
        |entry| {
            entry.action = "a".to_owned();
            entry.resource = "bc".to_owned();
        },
    );
    differ(
        |entry| entry.context = named([("ab", string("c"))]),
        |entry| entry.context = named([("a", string("bc"))]),
    );
    differ(
        |entry| entry.context = named([("s", set([string("ab"), string("c")]))]),
        |entry| entry.context = named([("s", set([string("a"), string("bc")]))]),
    );
}

#[test]
fn values_of_different_types_differ() {
    let text = || "1".to_owned();
    let values = [
        ContextValue::Bool(true),
        ContextValue::Long(1),
        ContextValue::String(text()),
        ContextValue::Entity(text()),
        ContextValue::Extension(text()),
        ContextValue::String(String::new()),
        ContextValue::Set(BTreeSet::new()),
        ContextValue::Record(BTreeMap::new()),
    ];
    let hashes: BTreeSet<_> = values
        .iter()
        .map(|value| {
            let mut entry = plain(Outcome::Allow);
            entry.context = named([("v", value.clone())]);
            entry.computed_hash()
        })
        .collect();
    assert_eq!(hashes.len(), values.len());
}

#[test]
fn nesting_is_part_of_the_encoding() {
    let one = || ContextValue::Long(1);
    differ(
        |entry| entry.context = named([("s", set([set([one()]), one()]))]),
        |entry| entry.context = named([("s", set([set([one(), one()])]))]),
    );
    differ(
        |entry| {
            let inner = named([("b", one())]);
            entry.context = named([("a", ContextValue::Record(inner)), ("c", one())]);
        },
        |entry| {
            let inner = named([("b", one()), ("c", one())]);
            entry.context = named([("a", ContextValue::Record(inner))]);
        },
    );
}

#[test]
fn the_same_context_records_the_same_bytes() {
    let first = context(json!({
        "b": [3, 1, 2], "a": { "z": "last", "a": true },
        "who": { "__entity": { "type": "Agent", "id": "child" } },
    }));
    let second = context(json!({
        "who": { "__entity": { "type": "Agent", "id": "child" } },
        "a": { "a": true, "z": "last" }, "b": [2, 3, 1, 1],
    }));
    let first = record(None, at(1), &first, &Decision::Allow).unwrap();
    for _ in 0..20 {
        let again = record(None, at(1), &second, &Decision::Allow).unwrap();
        assert_eq!(again, first);
    }
    let long = ContextValue::Long;
    let inner = named([("a", ContextValue::Bool(true)), ("z", string("last"))]);
    assert_eq!(
        first.context,
        named([
            ("a", ContextValue::Record(inner)),
            ("b", set([long(1), long(2), long(3)])),
            ("who", ContextValue::Entity(r#"Agent::"child""#.to_owned())),
        ])
    );
}

// The variant order decides the order of a set's elements, so it is pinned here.
#[test]
fn a_mixed_set_has_a_pinned_order() {
    let mut entry = plain(Outcome::Allow);
    let mixed = set([
        ContextValue::Extension("a".to_owned()),
        ContextValue::Record(named([("a", ContextValue::Long(1))])),
        set([ContextValue::Long(1)]),
        ContextValue::Entity("a".to_owned()),
        string("b"),
        string("a"),
        ContextValue::Long(1),
        ContextValue::Long(-2),
        ContextValue::Bool(true),
        ContextValue::Bool(false),
    ]);
    entry.context = named([("mixed", mixed)]);
    assert_eq!(
        hex(entry.computed_hash()),
        "c75100b0e1662111eb83201757ca48e062228a605d83b35e1820c93cff0d281d"
    );
}

#[test]
fn large_numbers_and_long_text_have_a_pinned_hash() {
    let mut entry = plain(Outcome::Allow);
    entry.sequence = (1 << 40) + 1;
    entry.context = named([
        ("large", ContextValue::Long((1 << 32) + 1)),
        ("lowest", ContextValue::Long(i64::MIN)),
        ("long", string(&"x".repeat(70_000))),
        (
            "many",
            ContextValue::Set((0..300).map(ContextValue::Long).collect()),
        ),
    ]);
    assert_eq!(
        hex(entry.computed_hash()),
        "df219fc121c8bf65b7273bd45a36a656c856fedeb9b511a51427277317e0da30"
    );
}

#[test]
fn values_that_differ_only_above_a_narrower_width_differ() {
    let value = |value: ContextValue| {
        move |entry: &mut Entry| entry.context = named([("v", value.clone())])
    };
    differ(
        value(ContextValue::Long(1)),
        value(ContextValue::Long((1 << 32) + 1)),
    );
    differ(value(string("x")), value(string(&"x".repeat(257))));
}

#[test]
fn an_extension_value_is_not_recorded_as_a_string() {
    let text = r#"ip("10.0.0.1")"#;
    let context = Context::from_pairs([
        ("ip".to_owned(), RestrictedExpression::new_ip("10.0.0.1")),
        (
            "text".to_owned(),
            RestrictedExpression::new_string(text.to_owned()),
        ),
    ])
    .unwrap();
    let entry = record(None, at(1), &context, &Decision::Allow).unwrap();
    assert_eq!(
        entry.context,
        named([
            ("ip", ContextValue::Extension(text.to_owned())),
            ("text", string(text)),
        ])
    );
}
