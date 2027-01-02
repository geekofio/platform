//! The published numbers, on both base URLs, with no token.

mod common;

use common::*;
use geekofio_server::APPROVAL_THRESHOLD_MICROS;
use geekofio_store::ledger::{self, Micros};
use serde_json::json;
use sqlx::PgPool;

async fn assert_published(servers: &[&Running; 2], cap: Option<i64>, test_instance: bool) {
    for server in servers {
        let answer = send(server.address, "GET", "/v0/published", None, b"").await;
        assert_eq!(answer.status, 200, "{answer:?}");
        let expected = json!({
            "approvalThresholdMicros": 25_000_000,
            "capMicros": cap,
            "testInstance": test_instance,
        });
        assert_eq!(answer.body, expected);
    }
}

#[sqlx::test(migrations = false)]
async fn a_cap_the_steward_sets_is_published_where_there_was_none(pool: PgPool) {
    assert_eq!(APPROVAL_THRESHOLD_MICROS, 25_000_000);
    let store = Store::new(&pool, false).await;
    let agents = serve(store.agents().await).await;
    let people = serve(store.people_server(None).await).await;
    assert_published(&[&agents, &people], None, false).await;

    let cap = Micros::new(99_000_000).unwrap();
    ledger::set_cap(&store.steward, cap).await.unwrap();
    assert_published(&[&agents, &people], Some(99_000_000), false).await;
}

#[sqlx::test(migrations = false)]
async fn a_marked_store_says_it_is_a_test_instance(pool: PgPool) {
    let store = Store::new(&pool, true).await;
    let agents = serve(store.agents().await).await;
    let people_server = serve(store.people_server(Some(people())).await).await;
    assert_published(&[&agents, &people_server], None, true).await;
    // A token is not looked at.
    let address = agents.address;
    let answer = send(address, "GET", "/v0/published", Some("nonsense"), b"").await;
    assert_eq!(answer.status, 200);
}

#[sqlx::test(migrations = false)]
async fn a_store_without_the_mark_knows_no_token(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let server = serve(store.people_server(None).await).await;
    for (method, path) in [("POST", "/v0/steward/stop"), ("GET", "/v0/steward/lease")] {
        let token = Some(LEASE_HOLDER);
        let answer = send(server.address, method, path, token, b"").await;
        assert_eq!(answer.said(), (401, "unauthenticated"));
    }
    assert_eq!(store.stops().await, [""; 0]);
}

#[sqlx::test(migrations = false)]
async fn what_cannot_be_read_is_unavailable_and_logged_without_detail(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let server = serve(store.agents().await).await;
    for table in ["geekofio.spending_total", "geekofio.test_instance"] {
        let sql = format!("revoke select on {table} from geekofio_gateway");
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
        let answer = send(server.address, "GET", "/v0/published", None, b"").await;
        assert_eq!(answer.said(), (503, "unavailable"));
        assert_eq!(answer.body["outcome"], "refused");
        assert_eq!(
            answer.body["detail"],
            "the gateway could not read or record"
        );
        let sql = format!("grant select on {table} to geekofio_gateway");
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
    }
    let logged = server.logged();
    assert_eq!(
        logged,
        [
            "GET readPublished 503 unavailable: SQLSTATE 42501",
            "GET readPublished 503 unavailable: the test mark cannot be read",
        ]
    );
}
