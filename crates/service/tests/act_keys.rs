//! The connections that hold keys: how many calls one agent may have on them, and what happens
//! when one cannot be had or is lost.

mod common;

use common::act::*;
use common::any::agents;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::PolicyFiles;
use geekofio_service::{
    Config, ConstructionError, Gateway, MAX_CALLS_PER_AGENT, MIN_KEY_CONNECTIONS, ServiceError,
    TooFewKeyConnections,
};
use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn too_few_connections_for_keys_are_refused_at_the_start(pool: PgPool) {
    let new = |key_connections| {
        let config = Config {
            key_connections,
            ..config()
        };
        Gateway::new(PolicyFiles::CARRIED, pool.clone(), config)
    };
    for too_few in [0, 1, MIN_KEY_CONNECTIONS - 1] {
        let refused = new(too_few).err();
        assert!(
            matches!(
                refused,
                Some(ConstructionError::KeyConnections(TooFewKeyConnections(n))) if n == too_few
            ),
            "{refused:?}"
        );
    }
    assert!(new(MIN_KEY_CONNECTIONS).is_ok());
}

#[sqlx::test(migrations = false)]
async fn one_agent_at_its_cap_does_not_stop_another(pool: PgPool) {
    assert_eq!(MAX_CALLS_PER_AGENT, 2);
    let world = World::new(pool).await;
    let gateway = gateway_over(session(&world.owner, "set role geekofio_gateway", 6).await);
    let ledger = world.hold_table("ledger_transaction", "share").await;

    let (first, second, ()) = tokio::join!(
        gateway_act(&gateway, "a"),
        gateway_act(&gateway, "b"),
        async {
            world.until_waiting(2, "ledger_transaction").await;
            let entries = world.entries().await;
            let third = gateway
                .act(&uid("lead"), &key("c"), fund("worker", 1))
                .await;
            assert!(matches!(third, Err(ServiceError::InFlight)), "{third:?}");
            assert_eq!(world.entries().await, entries);
            assert_eq!(world.count("geekofio.action where key = 'c'").await, 0);
            // A forbidden call takes no place, so it is still flagged.
            let rules = forbidden().remove(0);
            let flagged = act_on(&gateway, "lead", "c", rules).await;
            assert_eq!(refusal(flagged), ReasonCode::ForbiddenAction);
            let other = act_on(&gateway, "boss", "c", read_task()).await;
            assert_eq!(refusal(other), ReasonCode::NoExecutor);
            ledger.commit().await.unwrap();
        }
    );
    done(first);
    done(second);

    // Each place is given back.
    for name in ["c", "d", "e"] {
        done(act_on(&gateway, "lead", name, fund("worker", 1)).await);
    }
}

async fn gateway_act(gateway: &Gateway, name: &str) -> geekofio_service::Acted {
    act_on(gateway, "lead", name, fund("worker", 1)).await
}

#[sqlx::test(migrations = false)]
async fn without_a_connection_for_its_key_a_call_does_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let books = session(&world.owner, "set role geekofio_gateway", 2).await;
    let gateway = gateway_over(books.clone());
    // What connections opened from here on are given, those for keys among them.
    let options = books.connect_options().as_ref().clone();
    books.set_connect_options(options.database("no_such_database"));

    let error = gateway
        .act(&uid("lead"), &key("k"), read_task())
        .await
        .unwrap_err();

    assert!(matches!(error, ServiceError::Keys(_)), "{error}");
    assert_eq!(world.count("geekofio.action").await, 0);
    assert_eq!(world.entries().await, 0);
}

#[sqlx::test(migrations = false)]
async fn without_a_connection_for_its_key_a_fund_does_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let books = session(&world.owner, "set role geekofio_gateway", 2).await;
    let gateway = gateway_over(books.clone());
    // The pool is left full, so it opens no more and only the key's connection is refused.
    let both = [books.acquire().await, books.acquire().await];
    drop(both.map(Result::unwrap));
    let options = books.connect_options().as_ref().clone();
    books.set_connect_options(options.database("no_such_database"));

    let error = gateway
        .act(&uid("lead"), &key("k"), fund("worker", 1))
        .await
        .unwrap_err();

    assert!(matches!(error, ServiceError::Keys(_)), "{error}");
    assert_eq!(world.count("geekofio.action").await, 0);
    assert_eq!(world.entries().await, 0);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS);
}

/// The first call loses the connection that holds its key, and another registers the name
/// before the first gets to it.
#[sqlx::test(migrations = false)]
async fn a_name_found_taken_without_the_key_is_not_refused(pool: PgPool) {
    let world = World::new(pool).await;
    let held = world
        .hold_table("steward_check_in", "access exclusive")
        .await;

    let (first, ()) = tokio::join!(try_act(&world, "lead", "k", create("new", 1)), async {
        world.until_waiting(1, "steward_check_in").await;
        // The server lists every test's sessions, so this one's are picked out before any is
        // ended, which `offset 0` keeps in that order.
        let holder = "(select pid from pg_stat_activity
                where datname = current_database() and pid <> pg_backend_pid()
                  and query like '%pg_try_advisory_xact_lock($1)%'
               offset 0) as holders
            where pg_terminate_backend(pid, 5000)";
        assert_eq!(world.count(holder).await, 1);
        agents::propose_subordinate(&world.books, &uid("lead"), &uid("new"), soon())
            .await
            .unwrap();
        held.commit().await.unwrap();
    });

    assert!(matches!(first, Err(ServiceError::InFlight)), "{first:?}");
    assert_eq!(world.count("geekofio.action_end").await, 0);
    assert_eq!(world.entries().await, 0);
    assert!(proposed(&world, "new").await);
}
