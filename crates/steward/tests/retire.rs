//! The steward's retirement of a root agent.

mod common;

use common::store::approval::{AS_GATEWAY, uid};
use common::store::session;
use common::*;
use geekofio_store::audit;
use geekofio_store::ledger::{self, Account};
use sqlx::PgPool;

const RETIRE: [&str; 3] = ["agents", "retire", "boss"];

async fn create(pool: &PgPool, name: &str) {
    let line = [
        "agents",
        "create-root",
        name,
        "--expires",
        "2099-12-31",
        "--kind=lead",
        "--actions=readTask",
        "--yes",
    ];
    done(pool, &line).await;
}

async fn reasons(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("select reason from geekofio.agent_retirement")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_root_is_retired_once_and_its_money_goes_back(pool: PgPool) {
    migrate(&pool).await;
    create(&pool, "boss").await;
    done(&pool, &["cap", "set", "300", "--yes"]).await;
    done(&pool, &["allowance", "set", "boss", "1", "--yes"]).await;
    let held = async |account| ledger::balance(&pool, account).await.unwrap();
    assert_eq!(held(Account::Funding).await, -1_000_000);

    let output = refused(&pool, &RETIRE, "add --yes").await;
    assert!(output.out.contains("agents below it: 0"), "{}", output.out);
    assert_eq!(reasons(&pool).await, [""; 0]);
    let out = done(&pool, &[&RETIRE[..], &["--yes"]].concat()).await;

    assert!(
        out.ends_with("retired Geekofio::Agent::\"boss\"\n"),
        "{out}"
    );
    assert_eq!(reasons(&pool).await, ["lease_holder"]);
    assert_eq!(held(Account::Funding).await, 0);
    let listed = done(&pool, &["agents"]).await;
    assert!(listed.contains("retired"), "{listed}");
    refused(&pool, &[&RETIRE[..], &["--yes"]].concat(), "is retired").await;
    refused(&pool, &["agents", "retire", "ghost", "--yes"], "no agent").await;
}

#[sqlx::test(migrations = false)]
async fn a_subordinate_is_left_to_its_parent(pool: PgPool) {
    migrate(&pool).await;
    create(&pool, "boss").await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let kind = geekofio_store::kinds::Kind::new("lead", ["readTask"]).unwrap();
    let soon = std::time::SystemTime::now() + common::store::DAY;
    let (boss, child) = (uid("Agent", "boss"), uid("Agent", "child"));
    geekofio_store::agents::propose_subordinate(&gateway, &boss, &child, soon, &kind)
        .await
        .unwrap();

    let line = ["agents", "retire", "child", "--yes"];
    refused(&pool, &line, "its parent retires it").await;

    assert_eq!(reasons(&pool).await, [""; 0]);
    let head = audit::head(&gateway).await.unwrap();
    audit::verify(&gateway, &head).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn the_preview_counts_what_is_below_and_not_yet_retired(pool: PgPool) {
    migrate(&pool).await;
    create(&pool, "boss").await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let kind = geekofio_store::kinds::Kind::new("lead", ["readTask"]).unwrap();
    let soon = std::time::SystemTime::now() + common::store::DAY;
    for (parent, child) in [("boss", "one"), ("one", "two"), ("boss", "gone")] {
        let (parent, child) = (uid("Agent", parent), uid("Agent", child));
        geekofio_store::agents::propose_subordinate(&gateway, &parent, &child, soon, &kind)
            .await
            .unwrap();
        geekofio_store::agents::activate(&gateway, &child)
            .await
            .unwrap();
    }
    geekofio_store::agents::retire(&gateway, &uid("Agent", "gone"))
        .await
        .unwrap();

    let output = refused(&pool, &RETIRE, "add --yes").await;

    assert!(output.out.contains("agents below it: 2"), "{}", output.out);
}
