//! Every way to be turned down sends nothing. It leaves nothing held either, unless the
//! answer to the reservation was lost, or the release after a late refusal was not written.

mod common;

use std::time::Duration;

use common::any::agents;
use common::model::Server;
use common::*;
use geekofio_billing::{Billing, Refusal, StartError};
use geekofio_model::Refused;
use geekofio_store::ledger::{self, Account};
use geekofio_store::{StoreError, lease, stop};
use sqlx::{PgPool, Postgres, Transaction};

#[sqlx::test(migrations = false)]
async fn a_lease_that_has_lapsed_refuses(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    lease::check_in(&pool, Duration::from_micros(1))
        .await
        .unwrap();

    let why = refused(&billing, "worker", ask_for()).await;

    assert!(matches!(why, Refusal::LeaseNotCurrent), "{why:?}");
    assert_untouched(&pool, &server).await;
    lease::check_in(&pool, DAY).await.unwrap();
    billing.ask(&uid("worker"), ask_for()).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_lease_never_taken_refuses(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    run(
        &pool,
        "alter table geekofio.steward_check_in disable trigger all;
         delete from geekofio.steward_check_in",
    )
    .await;

    let why = refused(&billing, "worker", ask_for()).await;

    assert!(matches!(why, Refusal::LeaseNotCurrent), "{why:?}");
    assert_untouched(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn a_lease_that_cannot_be_read_refuses_as_unavailable(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    run(
        &pool,
        "revoke select on geekofio.steward_check_in from geekofio_gateway",
    )
    .await;

    let why = refused(&billing, "worker", ask_for()).await;

    assert!(matches!(why, Refusal::Unavailable(_)), "{why:?}");
    assert_untouched(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_that_may_not_act_refuses_as_does_one_below_it(pool: PgPool) {
    let (server, billing) = started(&pool).await;

    let unknown = refused(&billing, "nobody", ask_for()).await;
    let expires = std::time::SystemTime::now() + Duration::from_secs(600);
    agents::propose_subordinate(&pool, &uid("boss"), &uid("new"), expires)
        .await
        .unwrap();
    let proposed = refused(&billing, "new", ask_for()).await;
    agents::retire(&pool, &uid("lead")).await.unwrap();
    let retired = refused(&billing, "lead", ask_for()).await;
    let below = refused(&billing, "worker", ask_for()).await;

    for why in [&unknown, &proposed, &retired, &below] {
        assert!(matches!(why, Refusal::AgentNotActive(_)), "{why:?}");
    }
    assert!(matches!(
        below,
        Refusal::AgentNotActive(StoreError::AgentRetired(who)) if who == uid("lead").to_string()
    ));
    assert_untouched(&pool, &server).await;
    billing.ask(&uid("boss"), ask_for()).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn an_agent_that_has_expired_refuses(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    let soon = std::time::SystemTime::now() + Duration::from_millis(500);
    agents::propose_subordinate(&pool, &uid("boss"), &uid("brief"), soon)
        .await
        .unwrap();
    agents::activate(&pool, &uid("brief")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;

    let why = refused(&billing, "brief", ask_for()).await;

    assert!(
        matches!(why, Refusal::AgentNotActive(StoreError::AgentExpired(_))),
        "{why:?}"
    );
    assert_untouched(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn a_request_the_client_would_not_send_is_refused_by_its_reason(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    let mut unknown = ask_for();
    unknown.model = "claude-fable-5-2".into();
    let mut large = ask_for();
    large.system = Some("x".repeat(200_000));
    let mut none = ask_for();
    none.max_tokens = 0;

    let why = refused(&billing, "worker", unknown).await;
    assert!(matches!(why, Refusal::ModelNotAllowed), "{why:?}");
    let why = refused(&billing, "worker", large).await;
    assert!(matches!(why, Refusal::TooLarge), "{why:?}");
    let why = refused(&billing, "worker", none).await;
    assert!(
        matches!(why, Refusal::BadRequest(Refused::MaxTokens)),
        "{why:?}"
    );
    assert_untouched(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn no_room_says_where_there_is_none(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    let bound = bound(&server);

    cap(&pool, bound - 1).await;
    let why = refused(&billing, "worker", ask_for()).await;
    assert!(matches!(why, Refusal::NoRoomUnderCap), "{why:?}");
    cap(&pool, bound).await;
    let account = uid("worker").to_string();
    geekofio_store::ledger::give_back(
        &pool,
        &account,
        &uid("lead").to_string(),
        micros(PLENTY - bound + 1),
        "",
        None,
    )
    .await
    .unwrap();
    let why = refused(&billing, "worker", ask_for()).await;
    assert!(matches!(why, Refusal::NoRoomInBalance), "{why:?}");

    assert_untouched(&pool, &server).await;
    billing.ask(&uid("lead"), ask_for()).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_held_total_or_registry_is_busy(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    let held = hold_total(&pool).await;

    let why = refused(&billing, "worker", ask_for()).await;

    assert!(matches!(why, Refusal::Busy), "{why:?}");
    held.rollback().await.unwrap();
    assert_untouched(&pool, &server).await;
}

/// Replaces the built-in clock in this test's own database with a table the test sets.
const CLOCK: &str = "
    create table public.fake_clock (at timestamptz not null);
    insert into public.fake_clock values (pg_catalog.now() + interval '1 minute');
    grant select on public.fake_clock to public;
    alter function pg_catalog.clock_timestamp() rename to clock_timestamp_built_in;
    create function pg_catalog.clock_timestamp() returns timestamptz
      language sql as $$ select at from public.fake_clock $$
";

#[sqlx::test(migrations = false)]
async fn a_lease_refuses_from_the_instant_it_expires(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    run(&pool, CLOCK).await;
    run(
        &pool,
        "insert into geekofio.steward_check_in (expires_at) select at from public.fake_clock",
    )
    .await;

    let why = refused(&billing, "worker", ask_for()).await;

    assert!(matches!(why, Refusal::LeaseNotCurrent), "{why:?}");
    assert_untouched(&pool, &server).await;
}

/// Whether a session in this database waits for a lock.
async fn blocked(pool: &PgPool) -> bool {
    sqlx::query_scalar(
        "select exists (select from pg_stat_activity
          where datname = current_database() and wait_event_type = 'Lock')",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Holds the registry, so that no chain can be read.
async fn hold_agents(pool: &PgPool) -> Transaction<'static, Postgres> {
    let mut held = pool.begin().await.unwrap();
    sqlx::query("lock table geekofio.agent in access exclusive mode")
        .execute(&mut *held)
        .await
        .unwrap();
    held
}

/// Returns once a reservation is made and its call waits for the second reading of the
/// agents, which the lock it gives holds up. `total` is the month's total, held since before
/// the call was made.
async fn at_the_second_check(
    pool: &PgPool,
    total: Transaction<'static, Postgres>,
) -> Transaction<'static, Postgres> {
    until(async || blocked(pool).await).await;
    let agents = hold_agents(pool).await;
    total.rollback().await.unwrap();
    until(async || reservations(pool).await == 1 && blocked(pool).await).await;
    agents
}

#[sqlx::test(migrations = false)]
async fn a_stop_recorded_while_the_agents_are_read_is_seen_on_entry(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    let agents = hold_agents(&pool).await;
    let stopping = async {
        until(async || blocked(&pool).await).await;
        stop::stop(&pool, None).await.unwrap();
        agents.rollback().await.unwrap();
    };

    let (why, ()) = tokio::join!(refused(&billing, "worker", ask_for()), stopping);

    assert!(matches!(why, Refusal::Stopped(None)), "{why:?}");
    assert_untouched(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn a_stop_recorded_while_the_agents_are_read_again_is_seen(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    let total = hold_total(&pool).await;
    let stopping = async {
        let agents = at_the_second_check(&pool, total).await;
        stop::stop(&pool, None).await.unwrap();
        agents.rollback().await.unwrap();
    };

    let (why, ()) = tokio::join!(refused(&billing, "worker", ask_for()), stopping);

    assert!(matches!(why, Refusal::Stopped(None)), "{why:?}");
    assert_released(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn a_caller_that_leaves_before_the_request_is_sent_releases_it(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    let total = hold_total(&pool).await;
    let worker = uid("worker");

    let agents = tokio::select! {
        answer = billing.ask(&worker, ask_for()) => panic!("answered: {answer:?}"),
        agents = at_the_second_check(&pool, total) => agents,
    };

    agents.rollback().await.unwrap();
    until(async || charges(&pool).await.0 == [0]).await;
    assert_released(&pool, &server).await;
}

/// Asks, and does `meanwhile` while the reservation waits for the month's total.
async fn overtaken(pool: &PgPool, billing: &Billing, meanwhile: impl AsyncFnOnce()) -> Refusal {
    let held = hold_total(pool).await;
    let changing = async {
        until(async || blocked(pool).await).await;
        meanwhile().await;
        held.rollback().await.unwrap();
    };
    let (why, ()) = tokio::join!(refused(billing, "worker", ask_for()), changing);
    why
}

#[sqlx::test(migrations = false)]
async fn a_lease_that_lapses_while_the_reservation_waits_refuses(pool: PgPool) {
    let (server, billing) = started(&pool).await;

    let why = overtaken(&pool, &billing, async || {
        lease::check_in(&pool, Duration::from_micros(1))
            .await
            .unwrap();
    })
    .await;

    assert!(matches!(why, Refusal::LeaseNotCurrent), "{why:?}");
    assert_released(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_retired_while_the_reservation_waits_refuses(pool: PgPool) {
    let (server, billing) = started(&pool).await;

    let why = overtaken(&pool, &billing, async || {
        agents::retire(&pool, &uid("lead")).await.unwrap();
    })
    .await;

    // The retirement took the money back, so there is nothing left to reserve.
    assert!(matches!(why, Refusal::NoRoomInBalance), "{why:?}");
    assert_eq!(server.requests(), 0);
    assert_eq!(reservations(&pool).await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_stop_refuses_the_call_as_stopped(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    stop::stop(&pool, None).await.unwrap();

    let why = refused(&billing, "worker", ask_for()).await;

    assert!(matches!(why, Refusal::Stopped(None)), "{why:?}");
    assert_untouched(&pool, &server).await;
}

/// A resume renews nothing, and once the steward has checked in again calls go out.
#[sqlx::test(migrations = false)]
async fn a_resumed_stop_lets_calls_out_after_the_next_check_in(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    let id = stop::stop(&pool, None).await.unwrap().id;
    let seen = stop::latest(&pool).await.unwrap().unwrap().recorded;
    stop::resume(&pool, id, seen, "drill").await.unwrap();

    let why = refused(&billing, "worker", ask_for()).await;

    assert!(matches!(why, Refusal::LeaseNotCurrent), "{why:?}");
    assert_untouched(&pool, &server).await;
    lease::check_in(&pool, DAY).await.unwrap();
    billing.ask(&uid("worker"), ask_for()).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_stop_recorded_while_the_reservation_waits_refuses(pool: PgPool) {
    let (server, billing) = started(&pool).await;

    let why = overtaken(&pool, &billing, async || {
        stop::stop(&pool, None).await.unwrap();
    })
    .await;

    assert!(matches!(why, Refusal::Stopped(None)), "{why:?}");
    assert_released(&pool, &server).await;
}

/// The second reading finds the lease current, and the stop in the record all the same.
#[sqlx::test(migrations = false)]
async fn a_stop_resumed_while_the_reservation_waits_still_refuses(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    // Both readings carry a stop, and only which one differs.
    let earlier = stop::stop(&pool, None).await.unwrap().id;
    let seen = stop::latest(&pool).await.unwrap().unwrap().recorded;
    stop::resume(&pool, earlier, seen, "drill").await.unwrap();
    lease::check_in(&pool, DAY).await.unwrap();
    let mut recorded = None;

    let why = overtaken(&pool, &billing, async || {
        let id = stop::stop(&pool, None).await.unwrap().id;
        let seen = stop::latest(&pool).await.unwrap().unwrap().recorded;
        stop::resume(&pool, id, seen, "drill").await.unwrap();
        lease::check_in(&pool, DAY).await.unwrap();
        recorded = Some(id);
    })
    .await;

    assert!(
        matches!(why, Refusal::Stopped(id) if id == recorded),
        "{why:?}"
    );
    assert_released(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn a_stop_record_that_turns_unreadable_while_the_reservation_waits_refuses(pool: PgPool) {
    let (server, billing) = started(&pool).await;

    let why = overtaken(&pool, &billing, async || {
        run(
            &pool,
            "revoke select on geekofio.steward_stop from geekofio_gateway",
        )
        .await;
    })
    .await;

    assert!(matches!(why, Refusal::Unavailable(_)), "{why:?}");
    assert_released(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn a_stop_record_that_cannot_be_read_refuses(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    run(
        &pool,
        "revoke select on geekofio.steward_stop from geekofio_gateway",
    )
    .await;

    let why = refused(&billing, "worker", ask_for()).await;

    assert!(matches!(why, Refusal::Unavailable(_)), "{why:?}");
    assert_untouched(&pool, &server).await;
}

#[sqlx::test(migrations = false)]
async fn a_settlement_connection_that_cannot_be_opened_stops_the_start(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let mut settlement = settlement(&pool, AS_GATEWAY, PATIENCE);
    settlement.connect = settlement.connect.database("no_such_database");
    let gateway = pool_as(&pool, AS_GATEWAY).await;

    let start = Billing::start(gateway, settlement, client(&server)).await;

    assert!(matches!(start, Err(StartError::Database(_))));
}

#[sqlx::test(migrations = false)]
async fn a_model_call_returns_an_expired_subordinates_money(pool: PgPool) {
    let (_server, billing) = started(&pool).await;
    brief(&pool).await;
    let held = async |name: &str| {
        let name = uid(name).to_string();
        ledger::balance(&pool, Account::Agent(&name)).await.unwrap()
    };
    let before = held("boss").await;
    assert_eq!(held("brief").await, PLENTY);
    sqlx::raw_sql(
        "alter table geekofio.agent disable trigger agent_is_final;
         update geekofio.agent set expires_at = created_at + interval '1 microsecond'
          where uid like '%brief%';
         alter table geekofio.agent enable always trigger agent_is_final",
    )
    .execute(&pool)
    .await
    .unwrap();

    billing.ask(&uid("lead"), ask_for()).await.unwrap();

    assert_eq!(held("brief").await, 0);
    assert_eq!(held("boss").await, before + PLENTY);
}

#[sqlx::test(migrations = false)]
async fn a_sweep_that_cannot_finish_fails_no_model_call(pool: PgPool) {
    let (_server, billing) = started(&pool).await;
    brief(&pool).await;
    sqlx::raw_sql(
        "alter table geekofio.agent disable trigger agent_is_final;
         update geekofio.agent set expires_at = created_at + interval '1 microsecond'
          where uid like '%brief%';
         alter table geekofio.agent enable always trigger agent_is_final",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut held = pool.begin().await.unwrap();
    sqlx::query(
        "select from geekofio.ledger_account where agent_uid like '%brief%' for no key update",
    )
    .execute(&mut *held)
    .await
    .unwrap();

    billing.ask(&uid("worker"), ask_for()).await.unwrap();

    let retired: i64 = sqlx::query_scalar("select count(*) from geekofio.agent_retirement")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(retired, 0);
    held.commit().await.unwrap();
}

/// A stop begun and not committed, even one that writes no row.
#[sqlx::test(migrations = false)]
async fn a_stop_in_flight_reserves_and_sends_nothing(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    for role in ["geekofio_role_holder", "geekofio_steward"] {
        let mut open = pool.begin().await.unwrap();
        let held = format!(
            "set local role {role};
             insert into geekofio.steward_stop (text_id) select 1 where false;
             set local idle_in_transaction_session_timeout = 0;
             set local transaction_timeout = 0"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(held))
            .execute(&mut *open)
            .await
            .unwrap();

        let why = refused(&billing, "worker", ask_for()).await;

        assert!(matches!(why, Refusal::Busy), "{why:?}");
        assert_untouched(&pool, &server).await;
        open.rollback().await.unwrap();
    }
    billing.ask(&uid("worker"), ask_for()).await.unwrap();
}
