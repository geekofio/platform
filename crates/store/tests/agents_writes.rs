//! What each write through the Rust API sets for its own transaction, whatever the session has.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::{Duration, Instant};

use agent::*;
use books::*;
use common::session;
use geekofio_store::StoreError;
use geekofio_store::agents;
use sqlx::PgPool;

/// Makes all four writes, on a root and a subordinate named after `tag`.
async fn write_each(gateway: &PgPool, steward: &PgPool, tag: &str) {
    let root = uid(&format!("root-{tag}"));
    let sub = uid(&format!("sub-{tag}"));
    let expires = tomorrow();
    agents::create_root(steward, &root, false, expires)
        .await
        .unwrap();
    agents::propose_subordinate(gateway, &root, &sub, expires - Duration::from_secs(60))
        .await
        .unwrap();
    agents::activate(gateway, &sub).await.unwrap();
    agents::retire(gateway, &sub).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_session_default_of_a_higher_isolation_level_does_not_stop_a_write(pool: PgPool) {
    let books = empty(pool).await;
    for (level, gateway, steward) in [
        (
            "repeatable",
            "set role geekofio_gateway; set default_transaction_isolation = 'repeatable read'",
            "set role geekofio_steward; set default_transaction_isolation = 'repeatable read'",
        ),
        (
            "serializable",
            "set role geekofio_gateway; set default_transaction_isolation = serializable",
            "set role geekofio_steward; set default_transaction_isolation = serializable",
        ),
    ] {
        let gateway = session(&books.owner, gateway).await;
        let steward = session(&books.owner, steward).await;
        write_each(&gateway, &steward, level).await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_write_waits_for_the_disk_when_the_session_would_not(pool: PgPool) {
    let books = empty(pool).await;
    ok(
        &books.owner,
        "create table public.seen (id serial, name text, setting text);
         grant insert on public.seen to public;
         grant usage on sequence public.seen_id_seq to public;
         create function public.note() returns trigger language plpgsql as $$
         begin
             insert into public.seen (name, setting)
             values (tg_table_name, pg_catalog.current_setting('synchronous_commit'));
             return new;
         end $$;
         create trigger note after insert on geekofio.agent
           for each row execute function public.note();
         create trigger note after insert on geekofio.agent_activation
           for each row execute function public.note();
         create trigger note after insert on geekofio.agent_retirement
           for each row execute function public.note()",
    )
    .await;

    for (default, kept) in [
        ("off", "on"),
        ("local", "on"),
        ("remote_write", "on"),
        ("remote_apply", "remote_apply"),
    ] {
        let gateway = session(&books.owner, AS_GATEWAY).await;
        let steward = session(&books.owner, AS_STEWARD).await;
        for role in [&gateway, &steward] {
            ok(role, format!("set synchronous_commit = {default}")).await;
        }
        ok(&books.owner, "delete from public.seen").await;

        write_each(&gateway, &steward, default).await;

        let seen: Vec<(String, String)> =
            sqlx::query_as("select name, setting from public.seen order by id")
                .fetch_all(&books.owner)
                .await
                .unwrap();
        let row = |name: &str| (name.to_owned(), kept.to_owned());
        assert_eq!(
            seen,
            [
                row("agent"),
                row("agent"),
                row("agent_activation"),
                row("agent_retirement")
            ],
            "{default}"
        );
    }
}

async fn rows(pool: &PgPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "select (select count(*) from geekofio.agent),
                (select count(*) from geekofio.agent_activation),
                (select count(*) from geekofio.agent_retirement)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_held_registry_lock_gives_a_busy_error_and_writes_nothing(pool: PgPool) {
    let books = org(pool).await;
    ok(&books.gateway, child("pending", "lead")).await;
    let before = rows(&books.owner).await;
    let gateway = pool_of(&books.owner, AS_GATEWAY, 3).await;

    // Any role can take the lock.
    let mut holder = session(&books.owner, "set role pg_monitor")
        .await
        .begin()
        .await
        .unwrap();
    sqlx::raw_sql("select pg_advisory_xact_lock(hashtextextended('geekofio.agent', 0))")
        .execute(&mut *holder)
        .await
        .unwrap();

    let started = Instant::now();
    let (lead, new, pending) = (uid("lead"), uid("new"), uid("pending"));
    let writes = async {
        tokio::join!(
            agents::create_root(&books.steward, &new, false, tomorrow()),
            agents::propose_subordinate(&gateway, &lead, &new, tomorrow()),
            agents::activate(&gateway, &pending),
            agents::retire(&gateway, &lead),
        )
    };
    let (root, proposed, activated, retired) =
        tokio::time::timeout(Duration::from_secs(30), writes)
            .await
            .expect("a write waited without a limit");

    for result in [root, proposed, activated, retired] {
        assert!(matches!(result, Err(StoreError::AgentBusy)), "{result:?}");
    }
    assert!(started.elapsed() >= Duration::from_secs(4));
    holder.rollback().await.unwrap();
    assert_eq!(rows(&books.owner).await, before);
    agents::retire(&books.gateway, &uid("lead")).await.unwrap();
}
