//! What the tests of kinds name calls, roots and log entries with.

use geekofio_service::{Acted, Call, Kind};
use geekofio_store::agents as registry;
use geekofio_store::approval::RequestId;

use super::{Row, World, soon, uid};

pub fn kind(name: &str, actions: &[&str]) -> Kind {
    Kind::new(name, actions.iter().copied()).unwrap()
}

pub fn create_of(agent: &str, kind: Kind) -> Call {
    Call::CreateSubordinate {
        agent: agent.to_owned(),
        expires_at: soon(),
        budget_micros: 1,
        kind,
    }
}

/// A second root of `kind`, which approves it.
pub async fn root(world: &World, name: &str, kind: &Kind) {
    registry::create_root(&world.steward, &uid(name), false, soon(), kind)
        .await
        .unwrap();
}

pub fn queued(acted: Acted) -> RequestId {
    match acted {
        Acted::Held(id) => id,
        other => panic!("not held: {other:?}"),
    }
}

/// Whether the entry's context says `value` of the flag `name`.
pub fn has(row: &Row, name: &str, value: bool) -> bool {
    row.context
        .contains(&format!(r#"["{name}","bool",{value}]"#))
}
