//! Writes that race wait for one another, and the second sees what the first did.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use agent::*;
use books::*;
use common::code;
use geekofio_store::StoreError;
use geekofio_store::agents;
use sqlx::{AssertSqlSafe, PgPool};

/// Runs `second` while `first` is written and not yet committed, and returns how it ended.
async fn race(owner: &PgPool, role: &PgPool, first: String, second: String) -> Option<String> {
    let mut holder = role.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(first))
        .execute(&mut *holder)
        .await
        .unwrap();
    let other = pool_of(owner, "reset role", 1).await;
    let commit = async {
        until_blocked(owner).await;
        holder.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(execute(&other, second), commit);
    result.err().map(|error| {
        let constraint = error.as_database_error().and_then(|e| e.constraint());
        constraint.map_or_else(|| code(&error).unwrap(), str::to_owned)
    })
}

#[sqlx::test(migrations = false)]
async fn a_parent_retired_at_the_same_moment_takes_no_new_subordinate(pool: PgPool) {
    let books = org(pool).await;
    let (owner, gateway) = (&books.owner, &books.gateway);

    for (retired, parent) in [("worker", "worker"), ("lead", "worker2")] {
        if parent == "worker2" {
            join(gateway, "lead", parent).await;
        }
        let ended = race(owner, gateway, retirement(retired), child("x", parent)).await;
        assert_eq!(ended.as_deref(), Some("agent_parent_is_active"), "{parent}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_subordinate_registered_first_is_still_stopped(pool: PgPool) {
    let books = org(pool).await;
    let (owner, gateway) = (&books.owner, &books.gateway);
    ok(gateway, child("x", "lead")).await;

    let ended = race(owner, gateway, activation("x"), retirement("lead")).await;

    assert_eq!(ended, None);
    let chain = agents::chain(gateway, &uid("x")).await;
    assert!(
        matches!(chain, Err(StoreError::AgentRetired(_))),
        "{chain:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_proposal_retired_at_the_same_moment_is_not_activated(pool: PgPool) {
    let books = org(pool).await;
    let (owner, gateway) = (&books.owner, &books.gateway);

    for (name, retired) in [("x", "x"), ("y", "lead")] {
        ok(gateway, child(name, "lead")).await;
        let ended = race(owner, gateway, retirement(retired), activation(name)).await;
        assert_eq!(ended.as_deref(), Some("agent_activation_of_a_proposal"));
    }
}

#[sqlx::test(migrations = false)]
async fn two_orchestrators_at_the_same_moment_leave_one(pool: PgPool) {
    let books = empty(pool).await;
    let made = |name| root(name, true, "now() + interval '1 hour'");

    let ended = race(&books.owner, &books.steward, made("a"), made("b")).await;

    assert_eq!(ended.as_deref(), Some("agent_one_orchestrator"));
}

/// Returns once `count` sessions in this database wait for a lock.
async fn until_waiting(pool: &PgPool, count: i64) {
    for _ in 0..1000 {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity
              where datname = current_database() and wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting >= count {
            return;
        }
        ok(pool, "select pg_sleep(0.01)").await;
    }
    panic!("{count} sessions never waited");
}

#[sqlx::test(migrations = false)]
async fn a_parent_that_expires_during_the_wait_takes_nothing(pool: PgPool) {
    let books = empty(pool).await;
    let (owner, gateway) = (&books.owner, &books.gateway);
    let soon = "clock_timestamp() + interval '5 seconds'";
    ok(&books.steward, root("brief", false, soon)).await;
    ok(gateway, child("pending", "brief")).await;
    let writers = pool_of(owner, AS_GATEWAY, 2).await;

    let mut holder = owner.begin().await.unwrap();
    sqlx::raw_sql("select pg_advisory_xact_lock(hashtextextended('geekofio.agent', 0))")
        .execute(&mut *holder)
        .await
        .unwrap();
    let release = async {
        until_waiting(owner, 2).await;
        // Both writes have begun while the parent still lives, or this shows nothing.
        let alive = format!(
            "select expires_at > clock_timestamp() from geekofio.agent where id = {}",
            agent_id("brief")
        );
        let alive: bool = sqlx::query_scalar(AssertSqlSafe(alive))
            .fetch_one(owner)
            .await
            .unwrap();
        assert!(alive);
        let past = format!(
            "select pg_sleep_until(expires_at + interval '100 milliseconds')
               from geekofio.agent where id = {}",
            agent_id("brief")
        );
        ok(owner, past).await;
        holder.commit().await.unwrap();
    };

    let (proposed, activated, ()) = tokio::join!(
        execute(&writers, child("late", "brief")),
        execute(&writers, activation("pending")),
        release
    );

    for (result, rule) in [
        (proposed, "agent_parent_is_active"),
        (activated, "agent_activation_of_a_proposal"),
    ] {
        let error = result.expect_err(rule);
        let named = error.as_database_error().and_then(|e| e.constraint());
        assert_eq!(named, Some(rule), "{error}");
    }
}
