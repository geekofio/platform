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

/// An active subordinate of `kind`, registered past the rules of the service and, for the
/// while, of the database.
pub async fn join(world: &World, parent: &str, name: &str, kind: &Kind) {
    let set = |state: &str| {
        format!(
            "alter table geekofio.agent {state} trigger agent_kind_within_parent;
             alter table geekofio.agent_activation {state} trigger agent_kind_approved;
             alter table geekofio.agent_activation {state} trigger agent_kind_still_approved"
        )
    };
    world.sql(set("disable")).await;
    let (parent, name) = (uid(parent), uid(name));
    registry::propose_subordinate(&world.books, &parent, &name, soon(), kind)
        .await
        .unwrap();
    registry::activate(&world.books, &name).await.unwrap();
    world.sql(set("enable always")).await;
}

/// Deletes a kind's list, which only the tables' owner can do.
pub async fn unlist(world: &World, name: &str) {
    world
        .sql(format!(
            "alter table geekofio.agent_kind_action disable trigger agent_kind_is_final;
             delete from geekofio.agent_kind_action where kind_id =
                 (select id from geekofio.agent_kind where name = '{name}');
             alter table geekofio.agent_kind_action enable always trigger agent_kind_is_final"
        ))
        .await;
}
