#![allow(dead_code)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use geekofio_audit::{Entry, Head};
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid};
use geekofio_gateway::{ActionRequest, Decision};
use serde_json::{Value, json};

pub fn uid(source: &str) -> EntityUid {
    source.parse().unwrap()
}

pub fn context(value: Value) -> Context {
    Context::from_json_value(value, None).unwrap()
}

pub fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

pub fn record(
    previous: Option<&Entry>,
    time: SystemTime,
    context: &Context,
    decision: &Decision,
) -> Result<Entry, geekofio_audit::AuditError> {
    let chain = [uid(r#"Agent::"root""#), uid(r#"Agent::"child""#)];
    Entry::record(
        previous,
        time,
        &ActionRequest {
            chain: &chain,
            action: &uid(r#"Action::"push""#),
            resource: &uid(r#"Repo::"octo-org/example""#),
            context,
            entities: &Entities::empty(),
            now: at(100),
            lease_expires_at: at(200),
        },
        decision,
    )
}

pub fn chain(length: u64) -> Vec<Entry> {
    let context = context(json!({ "size": 1 }));
    let mut entries: Vec<Entry> = Vec::new();
    for second in 0..length {
        let next = record(entries.last(), at(100 + second), &context, &Decision::Allow).unwrap();
        entries.push(next);
    }
    entries
}

pub fn head(entries: &[Entry]) -> Head {
    Head::of(entries.last()).unwrap()
}
