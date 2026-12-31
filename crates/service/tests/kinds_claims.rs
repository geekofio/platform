//! A held request of a new kind is claimed on what it was filed with, whatever has approved
//! the kind since.

mod common;

use common::act::*;
use common::kinds::*;
use common::*;
use geekofio_gateway::DenyReason;
use geekofio_service::Call;
use geekofio_store::agents as registry;
use sqlx::PgPool;

/// Approves the kind `reader` as the next request is filed: after it was judged, and before
/// it is in the queue.
async fn approve_reader_while_filing(world: &World) {
    world
        .sql(
            "create function public.meanwhile() returns trigger language plpgsql
                 security definer as $$
             begin
                 -- A person makes a top-level agent of the kind, which approves it.
                 insert into geekofio.agent (uid, expires_at, kind_id)
                 select 'Geekofio::Agent::\"meanwhile\"', now() + interval '1 day', id
                   from geekofio.agent_kind where name = 'reader';
                 insert into geekofio.agent_kind_approval (kind_id)
                 select id from geekofio.agent_kind where name = 'reader';
                 return new;
             end $$;
             create trigger meanwhile before insert on geekofio.approval_request
                 for each row execute function public.meanwhile()",
        )
        .await;
}

#[sqlx::test(migrations = false)]
async fn two_waiting_requests_of_one_new_kind_both_carry_out(pool: PgPool) {
    let world = World::new(pool).await;
    let reader = kind("reader", &["readTask"]);
    let one = queued(act(&world, "lead", "1", create_of("one", reader.clone())).await);
    let two = queued(act(&world, "lead", "2", create_of("two", reader.clone())).await);
    world.answer(one, true).await;
    world.answer(two, true).await;

    // The first decision approved the kind after both were filed.
    done(act(&world, "lead", "2", create_of("two", reader.clone())).await);
    done(act(&world, "lead", "1", create_of("one", reader)).await);
    registry::chain(&world.books, &uid("one")).await.unwrap();
    registry::chain(&world.books, &uid("two")).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_claim_reads_the_kind_as_its_request_found_it(pool: PgPool) {
    let world = World::new(pool).await;
    let reader = kind("reader", &["readTask"]);
    let one = held(world.call("lead", create_of("one", reader.clone())).await);
    let two = held(world.call("lead", create_of("two", reader.clone())).await);
    world.answer(one, true).await;
    world.answer(two, true).await;

    for (name, id) in [("two", two), ("one", one)] {
        let call = create_of(name, reader.clone());
        allowed(world.claim("lead", call, id).await);
    }
    // Held for its budget alone, on a kind that was approved already.
    let big = || Call::CreateSubordinate {
        agent: "big".to_owned(),
        expires_at: soon(),
        budget_micros: THRESHOLD + 1,
        kind: reader.clone(),
    };
    let id = held(world.call("lead", big()).await);
    assert!(has(&world.last().await, "kindApproved", true));
    world.answer(id, true).await;
    allowed(world.claim("lead", big(), id).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_kind_approved_while_a_request_is_filed_leaves_its_approval_good(pool: PgPool) {
    let world = World::new(pool).await;
    let reader = kind("reader", &["readTask"]);
    approve_reader_while_filing(&world).await;

    let id = held(world.call("lead", create_of("one", reader.clone())).await);
    let row = world.last().await;
    assert!(has(&row, "kindApproved", false), "{}", row.context);
    assert_eq!(world.count("geekofio.agent_kind_approval").await, 2);
    world.answer(id, true).await;
    allowed(world.claim("lead", create_of("one", reader), id).await);
    let row = world.last().await;
    assert!(has(&row, "kindApproved", false), "{}", row.context);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_kind_approved_while_an_action_is_held_leaves_its_approval_good(pool: PgPool) {
    let world = World::new(pool).await;
    let reader = kind("reader", &["readTask"]);
    approve_reader_while_filing(&world).await;

    let id = queued(act(&world, "lead", "k", create_of("one", reader.clone())).await);
    world.answer(id, true).await;

    done(act(&world, "lead", "k", create_of("one", reader)).await);
    registry::chain(&world.books, &uid("one")).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_request_that_says_its_kind_was_approved_is_not_taken_at_its_word(pool: PgPool) {
    let world = World::new(pool).await;
    let reader = kind("reader", &["readTask"]);
    root(&world, "reads", &reader).await;
    let big = || Call::CreateSubordinate {
        agent: "big".to_owned(),
        expires_at: soon(),
        budget_micros: THRESHOLD + 1,
        kind: reader.clone(),
    };
    let id = held(world.call("lead", big()).await);
    world.answer(id, true).await;
    world
        .sql(
            "alter table geekofio.agent_kind_approval disable trigger agent_kind_is_final;
             delete from geekofio.agent_kind_approval where kind_id =
                 (select id from geekofio.agent_kind where name = 'reader')",
        )
        .await;

    let outcome = world.gateway.claim(&uid("lead"), big(), id).await;

    let reason = denied(outcome.unwrap());
    assert!(
        matches!(&reason, DenyReason::RegistryRefused { message } if message.contains("approved")),
        "{reason:?}"
    );
    // The decision, then why the good claim permits nothing.
    world.tally(2).await;
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some("registry_refused"));
    assert!(row.context.contains("approvalRequest"), "{}", row.context);
    registry::proposal(&world.books, &uid("big"))
        .await
        .unwrap_err();
    world.finish().await;
}
