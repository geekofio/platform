//! What changes between the reading of the agents and the reading of the lease.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use common::model::Server;
use common::*;
use geekofio_billing::{Billing, Refusal};
use geekofio_store::{StoreError, agents, ledger};
use sqlx::PgPool;

/// Replaces the built-in clock with one that gives `THEN` from the second reading it gives
/// while `WHEN` holds. The first is the agents', the second the lease's.
const CLOCK_JUMPS: &str = "
    create sequence public.readings;
    alter function pg_catalog.clock_timestamp() rename to clock_timestamp_built_in;
    create function pg_catalog.clock_timestamp() returns timestamptz
      language plpgsql volatile security definer as $$
    begin
        if WHEN then
            if pg_catalog.nextval('public.readings') > 1 then
                return THEN;
            end if;
        end if;
        return pg_catalog.clock_timestamp_built_in();
    end $$
";

const ONCE_RESERVED: &str = "exists (select from geekofio.model_reservation)";
const AN_HOUR_ON: &str = "pg_catalog.clock_timestamp_built_in() + interval '1 hour'";

async fn jump(pool: &PgPool, when: &str, then: &str) {
    run(
        pool,
        CLOCK_JUMPS.replace("WHEN", when).replace("THEN;", then),
    )
    .await;
}

/// The very instant at which `brief` expires.
fn at_expiry() -> String {
    format!(
        "(select a.expires_at from geekofio.agent a where a.uid = '{}')",
        uid("brief")
    )
}

/// An agent that expires in half an hour, with money.
async fn brief(pool: &PgPool) {
    let soon = SystemTime::now() + Duration::from_secs(1800);
    let (boss, brief) = (uid("boss"), uid("brief"));
    agents::propose_subordinate(pool, &boss, &brief, soon)
        .await
        .unwrap();
    agents::activate(pool, &brief).await.unwrap();
    let (from, to) = (boss.to_string(), brief.to_string());
    ledger::delegate(pool, &from, &to, micros(PLENTY), "")
        .await
        .unwrap();
}

async fn assert_expired(pool: &PgPool, billing: &Billing) {
    let why = refused(billing, "brief", ask_for()).await;

    assert!(
        matches!(&why, Refusal::AgentNotActive(StoreError::AgentExpired(who))
            if *who == uid("brief").to_string()),
        "{why:?}"
    );
    // The clock runs true again for what reads the database after.
    run(pool, "alter sequence public.readings restart").await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_that_expires_between_the_two_reads_is_refused(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    brief(&pool).await;
    jump(&pool, "true", &format!("{AN_HOUR_ON};")).await;

    assert_expired(&pool, &billing).await;

    assert_untouched(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_is_refused_from_the_instant_it_expires(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    brief(&pool).await;
    jump(&pool, "true", &format!("{};", at_expiry())).await;

    assert_expired(&pool, &billing).await;

    assert_untouched(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn a_reservation_is_released_from_the_instant_its_agent_expires(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    brief(&pool).await;
    jump(&pool, ONCE_RESERVED, &format!("{};", at_expiry())).await;

    assert_expired(&pool, &billing).await;

    assert_released(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_that_expires_between_the_second_two_reads_is_released(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    brief(&pool).await;
    jump(&pool, ONCE_RESERVED, &format!("{AN_HOUR_ON};")).await;

    assert_expired(&pool, &billing).await;

    assert_released(&pool, &server).await;
}

/// A wait for the pool between the two reads would let an agent be retired unseen.
#[sqlx::test(migrations = false)]
async fn each_check_takes_one_connection_from_the_pool(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let taken = Arc::new(AtomicUsize::new(0));
    let counted = taken.clone();
    let gateway = role(AS_GATEWAY)
        .max_connections(1)
        .min_connections(1)
        .before_acquire(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(true) })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let settlement = settlement(&pool, AS_GATEWAY, PATIENCE);
    let billing = Billing::start(gateway, settlement, client(&server))
        .await
        .unwrap();
    billing.ask(&uid("worker"), ask_for()).await.unwrap();
    let before = taken.load(Ordering::SeqCst);

    billing.ask(&uid("worker"), ask_for()).await.unwrap();

    // The check on entry, the reservation, and the check after it.
    assert_eq!(taken.load(Ordering::SeqCst) - before, 3);
}
