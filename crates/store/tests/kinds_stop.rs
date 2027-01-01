//! Charter 3.6: a stop ends the approval of a kind that no agent has been created under.

#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/kinds.rs"]
mod named;

use books::*;
use common::approval::{Action, answer, context, file, uid as typed};
use common::session;
use geekofio_store::kinds::{self, Kind};
use geekofio_store::{StoreError, agents, stop, transaction};
use named::{kind, registry, soon, uid};
use serde_json::json;
use sqlx::PgPool;

fn reader() -> Kind {
    kind("reader", &["readTask"])
}

async fn root(books: &Books, name: &str, kind: &Kind) {
    agents::create_root(&books.steward, &uid(name), false, soon(), kind)
        .await
        .unwrap();
}

async fn propose(books: &Books, name: &str) {
    agents::propose_subordinate(&books.gateway, &uid("boss"), &uid(name), soon(), &reader())
        .await
        .unwrap();
}

async fn activate(books: &Books, name: &str) -> Result<(), StoreError> {
    agents::activate(&books.gateway, &uid(name)).await
}

/// A person approves `reader` on a request that shows it, which creates no agent.
async fn approve(books: &Books) {
    let shown = json!({ "kindName": "reader", "kindActionsHash": reader().actions_hash() });
    let request = Action {
        chain: vec![uid("boss")],
        action: typed("Action", "createSubordinate"),
        resource: uid("one"),
        context: context(shown),
    };
    let id = file(&books.gateway, &request).await;
    answer(&books.steward, id, true).await;
}

/// `boss` over the proposals `one` and `two` of an approved kind that no agent is created
/// under.
async fn approved_and_unused(pool: PgPool) -> Books {
    let books = registry(pool).await;
    root(&books, "boss", &kind("alpha", &["readTask", "writeTask"])).await;
    propose(&books, "one").await;
    propose(&books, "two").await;
    approve(&books).await;
    books
}

async fn stands(books: &Books) -> bool {
    kinds::approved(&books.gateway, "reader").await.unwrap()
}

async fn listed(books: &Books) -> Vec<String> {
    let public = kinds::public(&books.steward).await.unwrap();
    public
        .iter()
        .map(|listed| listed.kind.name().to_owned())
        .collect()
}

/// A stop, reviewed and resumed.
async fn halt(books: &Books) {
    let stopped = stop::stop(&books.steward, None).await.unwrap();
    common::resume(&books.steward, stopped.id, "reviewed")
        .await
        .unwrap();
}

fn refused_as_unapproved(outcome: &Result<(), StoreError>) -> bool {
    matches!(outcome, Err(StoreError::KindUnapproved(_)))
}

async fn count(books: &Books, table: &'static str) -> i64 {
    let sql = sqlx::AssertSqlSafe(format!("select count(*) from geekofio.{table}"));
    sqlx::query_scalar(sql)
        .fetch_one(&books.owner)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_stop_voids_an_approval_no_agent_was_created_under(pool: PgPool) {
    let books = approved_and_unused(pool).await;
    assert!(stands(&books).await);
    assert_eq!(listed(&books).await, ["alpha", "reader"]);

    halt(&books).await;

    assert!(!stands(&books).await);
    assert_eq!(listed(&books).await, ["alpha"]);
    let refused = activate(&books, "one").await;
    assert!(refused_as_unapproved(&refused), "{refused:?}");
    // The kind keeps its name and list, and a new approval of them restores it.
    let found = kinds::find(&books.gateway, "reader").await.unwrap();
    assert_eq!(found, Some(reader()));
    approve(&books).await;
    assert!(stands(&books).await);
    assert_eq!(listed(&books).await, ["alpha", "reader"]);
    activate(&books, "one").await.unwrap();
    // One approval for each time it was given.
    assert_eq!(count(&books, "agent_kind_approval").await, 3);
}

#[sqlx::test(migrations = false)]
async fn a_kind_an_agent_was_created_under_outlasts_a_stop(pool: PgPool) {
    let books = approved_and_unused(pool).await;
    // Proposing is not creating, and nor is a proposal that was refused and retired.
    agents::retire(&books.gateway, &uid("two")).await.unwrap();
    activate(&books, "one").await.unwrap();

    halt(&books).await;

    assert!(stands(&books).await);
    agents::chain(&books.gateway, &uid("one")).await.unwrap();
    propose(&books, "three").await;
    activate(&books, "three").await.unwrap();
    // A retired agent was still created.
    agents::retire(&books.gateway, &uid("one")).await.unwrap();
    agents::retire(&books.gateway, &uid("three")).await.unwrap();
    halt(&books).await;
    assert!(stands(&books).await);
    assert_eq!(listed(&books).await, ["alpha", "reader"]);
}

#[sqlx::test(migrations = false)]
async fn a_root_creates_its_kind_in_the_act_that_approves_it(pool: PgPool) {
    let books = approved_and_unused(pool).await;
    halt(&books).await;
    assert!(!stands(&books).await);

    root(&books, "reads", &reader()).await;
    halt(&books).await;

    assert!(stands(&books).await);
    activate(&books, "one").await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_stop_that_commits_during_a_first_creation_leaves_no_agent(pool: PgPool) {
    let books = approved_and_unused(pool).await;
    let mut open = transaction(&books.gateway).await.unwrap();
    agents::activate_in(&mut open, &uid("one")).await.unwrap();

    // The activation holds up no stop.
    halt(&books).await;
    let committed = open.commit().await;

    assert!(committed.is_err(), "{committed:?}");
    assert_eq!(count(&books, "agent_activation").await, 0);
    assert!(!stands(&books).await);
}

#[sqlx::test(migrations = false)]
async fn two_creations_in_one_transaction_do_not_keep_each_other(pool: PgPool) {
    let books = approved_and_unused(pool).await;
    for (names, stopped) in [(&["one", "two"][..], true), (&["one"], true)] {
        let mut open = transaction(&books.gateway).await.unwrap();
        for name in names {
            agents::activate_in(&mut open, &uid(name)).await.unwrap();
        }
        if stopped {
            halt(&books).await;
        }
        let committed = open.commit().await;
        assert!(committed.is_err(), "{names:?}: {committed:?}");
        assert_eq!(count(&books, "agent_activation").await, 0);
        assert!(!stands(&books).await);
        approve(&books).await;
    }
    // With no stop between, one commits, and so do two.
    let mut open = transaction(&books.gateway).await.unwrap();
    agents::activate_in(&mut open, &uid("one")).await.unwrap();
    agents::activate_in(&mut open, &uid("two")).await.unwrap();
    open.commit().await.unwrap();
    halt(&books).await;
    assert!(stands(&books).await);
}

#[sqlx::test(migrations = false)]
async fn no_role_says_which_transaction_made_an_activation(pool: PgPool) {
    let books = approved_and_unused(pool).await;
    let forged = "insert into geekofio.agent_activation (agent_id, made_in)
                  select id, '1' from geekofio.agent where parent_id is not null";
    denied(&books.gateway, forged).await;
    denied(&books.steward, forged).await;
    activate(&books, "one").await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_first_creation_waits_for_a_stop_in_flight(pool: PgPool) {
    let books = approved_and_unused(pool).await;
    let mut stopping = books.steward.begin().await.unwrap();
    sqlx::query("insert into geekofio.steward_stop default values")
        .execute(&mut *stopping)
        .await
        .unwrap();
    let gateway = session(&books.owner, AS_GATEWAY).await;
    let creating = tokio::spawn(async move { agents::activate(&gateway, &uid("one")).await });
    until_waiting(&books.owner, "agent_activation").await;

    stopping.commit().await.unwrap();

    let refused = creating.await.unwrap();
    assert!(refused_as_unapproved(&refused), "{refused:?}");
    assert_eq!(count(&books, "agent_activation").await, 0);
}

/// Returns once a statement that names `what` waits for a lock.
async fn until_waiting(owner: &PgPool, what: &str) {
    let sql = format!(
        "select count(*) from pg_stat_activity where datname = current_database()
           and (wait_event_type = 'Lock' or wait_event = 'PgSleep') and query like '%{what}%'"
    );
    let waiting = async {
        loop {
            let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.clone()))
                .fetch_one(owner)
                .await
                .unwrap();
            if count > 0 {
                return;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
        .await
        .expect("nothing waited");
}

#[sqlx::test(migrations = false)]
async fn a_stop_record_that_cannot_be_read_approves_nothing(pool: PgPool) {
    let books = approved_and_unused(pool).await;
    ok(
        &books.owner,
        "revoke select on geekofio.steward_stop from geekofio_gateway",
    )
    .await;

    let approved = kinds::approved(&books.gateway, "reader").await;
    assert!(
        matches!(approved, Err(StoreError::Database(_))),
        "{approved:?}"
    );
    let refused = activate(&books, "one").await;
    assert!(
        matches!(refused, Err(StoreError::Database(_))),
        "{refused:?}"
    );
    assert_eq!(count(&books, "agent_activation").await, 0);
}
