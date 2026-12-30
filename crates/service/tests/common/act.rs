//! What the tests of [`Gateway::act`] share.

use geekofio_audit::ReasonCode;
use geekofio_service::{Acted, Gateway, Key, ServiceError};
use geekofio_store::approval::RequestId;
use geekofio_store::{agents, audit};

use super::*;

pub fn key(name: &str) -> Key {
    Key::new(name).unwrap()
}

pub async fn try_act(
    world: &World,
    agent: &str,
    name: &str,
    call: Call,
) -> Result<Acted, ServiceError> {
    world.gateway.act(&uid(agent), &key(name), call).await
}

pub async fn act(world: &World, agent: &str, name: &str, call: Call) -> Acted {
    try_act(world, agent, name, call).await.unwrap()
}

pub async fn act_on(gateway: &Gateway, agent: &str, name: &str, call: Call) -> Acted {
    gateway.act(&uid(agent), &key(name), call).await.unwrap()
}

pub fn done(acted: Acted) -> u64 {
    match acted {
        Acted::Done { sequence } => sequence,
        other => panic!("not done: {other:?}"),
    }
}

pub fn waiting(acted: Acted) -> RequestId {
    match acted {
        Acted::Held(request) => request,
        other => panic!("not held: {other:?}"),
    }
}

pub fn refusal(acted: Acted) -> ReasonCode {
    match acted {
        Acted::Refused { reason, .. } => reason,
        other => panic!("not refused: {other:?}"),
    }
}

/// The log's outcomes, each under its reason if it has one. The log verifies.
pub async fn outcomes(world: &World) -> Vec<String> {
    let head = audit::head(&world.books).await.unwrap();
    audit::verify(&world.books, &head).await.unwrap();
    world
        .log()
        .await
        .into_iter()
        .map(|row| row.reason.unwrap_or(row.outcome))
        .collect()
}

/// Ledger rows that an action made.
pub async fn movements(world: &World) -> i64 {
    world
        .count("geekofio.ledger_transaction where action_id is not null")
        .await
}

pub async fn active(world: &World, name: &str) -> bool {
    agents::chain(&world.books, &uid(name)).await.is_ok()
}

pub async fn proposed(world: &World, name: &str) -> bool {
    agents::proposal(&world.books, &uid(name)).await.is_ok()
}

pub async fn retired(world: &World, name: &str) -> bool {
    let row = format!(
        "geekofio.agent_retirement r join geekofio.agent a on a.id = r.agent_id
          where a.uid = '{}'",
        text(name)
    );
    world.count(&row).await == 1
}

/// The log ends in an `allow` and then the `done` that names it, at `sequence`.
pub async fn assert_logged_before_and_after(world: &World, sequence: u64) {
    let log = world.log().await;
    let [.., allow, done] = log.as_slice() else {
        panic!("{log:?}");
    };
    assert_eq!([&*allow.outcome, &*done.outcome], ["allow", "done"]);
    assert_eq!(done.sequence, i64::try_from(sequence).unwrap());
    assert_eq!(
        [&allow.chain, &done.chain],
        [&done.chain, &allow.chain],
        "one agent"
    );
    assert_eq!(allow.action, done.action);
    assert_eq!(allow.resource, done.resource);
    let hash: String = allow.hash.iter().map(|b| format!("{b:02x}")).collect();
    for key in [
        format!(r#"["completesSequence","long",{}]"#, allow.sequence),
        format!(r#"["completesHash","string","{hash}"]"#),
    ] {
        assert!(done.context.contains(&key), "{}", done.context);
    }
    assert!(!allow.context.contains("completes"), "{}", allow.context);
}

/// Has every insert into the ledger run `body` first, as PL/pgSQL.
pub async fn plant(world: &World, body: &str) {
    world
        .sql(format!(
            "create function public.planted() returns trigger language plpgsql
                 security definer as $$ begin {body} return new; end $$;
             create trigger planted before insert on geekofio.ledger_transaction
                 for each row execute function public.planted();"
        ))
        .await;
}

pub async fn unplant(world: &World) {
    world.sql("drop function public.planted() cascade").await;
}

/// Raises what the database raises when a rule named `constraint` refuses.
pub fn raise(constraint: &str) -> String {
    format!("raise exception using errcode = 'check_violation', constraint = '{constraint}';")
}
