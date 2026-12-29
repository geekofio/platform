//! What the caller supplies as a name: at its bound, past it, and with characters that need
//! escaping.

mod common;

use common::*;
use geekofio_gateway::DenyReason;
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_service::{Call, MAX_AGENT_UID_CHARS, MAX_ID_BYTES};
use geekofio_store::agents;
use sqlx::PgPool;

const AWKWARD: [&str; 8] = [
    "\"",
    "\\",
    "a\nb",
    "a\0b",
    "\u{202e}txt",
    "漢字 é",
    "\"); permit(principal, action, resource); //",
    "Geekofio::Agent::\"boss\"",
];

/// The longest plain id whose uid the registry holds.
fn longest() -> String {
    "a".repeat(MAX_AGENT_UID_CHARS - text("").chars().count())
}

fn finding(id: &str) -> Call {
    Call::WriteFinding {
        finding: id.to_owned(),
    }
}

fn as_logged(kind: &str, id: &str) -> String {
    let uid = format!("Geekofio::{kind}::{id:?}");
    uid.parse::<EntityUid>().unwrap().to_string()
}

async fn assert_invalid(world: &World, agent: &str, call: Call, detail: &str) {
    let kind = call.resource_type();
    let reason = denied(world.call(agent, call).await);
    let message = detail.to_owned();
    assert_eq!(reason, DenyReason::InvalidIdentifier { message });
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some("invalid_identifier"));
    assert_eq!(row.detail(), detail);
    // The refused text stays out of the log.
    assert_eq!(row.resource, format!("Geekofio::{kind}::\"\""));
}

#[sqlx::test(migrations = false)]
async fn a_resource_identifier_is_bounded_in_bytes(pool: PgPool) {
    let world = World::new(pool).await;
    for id in ["a".repeat(MAX_ID_BYTES), "é".repeat(MAX_ID_BYTES / 2)] {
        allowed(world.call("lead", finding(&id)).await);
        assert_eq!(world.last().await.resource, as_logged("Finding", &id));
        let over = format!("{id}a");
        let detail = format!("the identifier is 257 bytes, the limit is {MAX_ID_BYTES}");
        assert_invalid(&world, "lead", finding(&over), &detail).await;
        // A forbidden action is flagged, and its identifier is refused as well.
        let rules = Call::ModifyRules { rules: over };
        let message = detail.clone();
        let refusal = DenyReason::InvalidIdentifier { message };
        let reason = denied(world.call("lead", rules).await);
        assert_eq!(reason, forbidden_for("lead", refusal));
        let row = world.last().await;
        assert_eq!(row.reason.as_deref(), Some("forbidden_action"));
        assert_eq!(row.resource, "Geekofio::Rules::\"\"");
    }
    assert_invalid(&world, "lead", finding(""), "the identifier is empty").await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn characters_that_need_escaping_stay_one_identifier(pool: PgPool) {
    let world = World::new(pool).await;
    for id in AWKWARD {
        allowed(world.call("lead", finding(id)).await);
        assert_eq!(world.last().await.resource, as_logged("Finding", id));
    }
    for id in AWKWARD {
        allowed(world.call("lead", create(id, 1)).await);
        assert_eq!(world.last().await.resource, as_logged("Agent", id));
        agents::activate(&world.books, &uid(id)).await.unwrap();
        allowed(world.call(id, read_task()).await);
        assert_eq!(world.last().await.chain.last(), Some(&text(id)));
        allowed(world.call("lead", retire(id)).await);
    }
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_id_is_bounded_by_what_the_registry_holds(pool: PgPool) {
    let world = World::new(pool).await;
    let (most, over) = (longest(), format!("{}a", longest()));
    let detail = "an agent's uid is 257 characters, the limit is 256";
    for call in [create(&over, 1), fund(&over, 1), retire(&over)] {
        assert_invalid(&world, "lead", call, detail).await;
    }
    for call in [create("", 1), fund("", 1), retire("")] {
        assert_invalid(&world, "lead", call, "the identifier is empty").await;
    }
    allowed(world.call("lead", create(&most, 1)).await);
    agents::activate(&world.books, &uid(&most)).await.unwrap();
    allowed(world.call(&most, read_task()).await);
    allowed(world.call("lead", fund(&most, 1)).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn the_acting_agents_uid_is_checked_before_it_is_logged(pool: PgPool) {
    let world = World::new(pool).await;
    let most = longest();
    let reason = denied(world.call(&most, read_task()).await);
    assert_eq!(reason, DenyReason::UnknownAgent { agent: text(&most) });
    assert_eq!(world.last().await.chain, [text(&most)]);

    let reason = denied(world.call(&format!("{most}a"), read_task()).await);
    let message = "an agent's uid is 257 characters, the limit is 256".to_owned();
    assert_eq!(reason, DenyReason::InvalidIdentifier { message });
    assert_eq!(world.last().await.chain, Vec::<String>::new());

    let stranger: EntityUid = "Geekofio::Finding::\"boss\"".parse().unwrap();
    let reason = denied(world.call_as(&stranger, read_task()).await);
    let message = "the acting agent is not a Geekofio::Agent".to_owned();
    assert_eq!(reason, DenyReason::InvalidIdentifier { message });
    assert_eq!(world.last().await.chain, [stranger.to_string()]);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_id_far_too_long_is_refused_before_it_is_escaped(pool: PgPool) {
    let world = World::new(pool).await;
    let most = 4 * MAX_AGENT_UID_CHARS;
    for (bytes, detail) in [
        (most, "an agent's uid is 1043 characters, the limit is 256"),
        (most + 1, "an agent's id is 1025 bytes, the limit is 1024"),
    ] {
        let id = "a".repeat(bytes);
        assert_invalid(&world, "lead", create(&id, 1), detail).await;
        let reason = denied(world.call(&id, read_task()).await);
        let message = detail.to_owned();
        assert_eq!(reason, DenyReason::InvalidIdentifier { message });
        assert_eq!(world.last().await.chain, Vec::<String>::new());
    }
    world.finish().await;
}
