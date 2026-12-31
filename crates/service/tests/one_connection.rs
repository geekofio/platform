//! A wait for the pool between the recheck's reads would let an agent be retired unseen.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::held::*;
use common::*;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

/// A pool of one connection in the gateway's role.
async fn only_one(pool: &PgPool, taken: Arc<AtomicUsize>) -> PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::raw_sql("set role geekofio_gateway")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .before_acquire(move |_, _| {
            taken.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(true) })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn each_recheck_takes_one_connection_from_the_pool(pool: PgPool) {
    let world = World::new(pool).await;
    let taken = Arc::new(AtomicUsize::new(0));
    let gateway = gateway_over(only_one(&world.owner, taken.clone()).await);

    // A call with no subordinate, one about an active one and one about a proposed one. Each
    // count is what the decision takes, the expiry sweep's and its entry's included, and one
    // for the recheck.
    for (call, connections) in [
        (read_task(), 7),
        (fund("worker", 1), 13),
        (create("new", 1), 14),
    ] {
        let before = taken.load(Ordering::SeqCst);
        allowed(gateway.call(&uid("lead"), call.clone()).await.unwrap());
        assert_eq!(
            taken.load(Ordering::SeqCst) - before,
            connections,
            "{call:?}"
        );
    }
}

#[sqlx::test(migrations = false)]
async fn a_recheck_does_not_wait_for_the_pool_once_it_has_read_the_agents(pool: PgPool) {
    let world = World::new(pool).await;
    let one = only_one(&world.owner, Arc::default()).await;
    let gateway = gateway_over(one.clone());
    let lead = uid("lead");
    let log = world.hold_log().await;
    let call = gateway.call(&lead, read_task());
    tokio::pin!(call);

    let in_line = async {
        world.until_waiting(1, LOG).await;
        // The recheck's read of the agents will wait for this.
        // The log's entry does not read this table.
        let agents = world
            .hold_table("agent_activation", "access exclusive")
            .await;
        log.commit().await.unwrap();
        world.until_waiting(1, "geekofio.agent_activation").await;
        // In line for the connection, ahead of anything the recheck asks for later.
        let (other, ()) = tokio::join!(one.acquire(), async {
            agents.commit().await.unwrap();
        });
        other.unwrap()
    };
    tokio::pin!(in_line);
    let mut answered = None;
    let other = loop {
        tokio::select! {
            outcome = &mut call, if answered.is_none() => answered = Some(outcome),
            other = &mut in_line => break other,
        }
    };
    if answered.is_none() {
        answered = tokio::time::timeout(Duration::from_secs(5), &mut call)
            .await
            .ok();
    }
    retire_now(&world, "lead").await;
    drop(other);

    match answered {
        Some(outcome) => allowed(outcome.unwrap()),
        None => panic!("permitted after the retirement: {:?}", call.await),
    }
}
