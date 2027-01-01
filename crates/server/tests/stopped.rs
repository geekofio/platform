//! A check-in and a decision while the system is stopped, which are refused as such and not as
//! not built.

mod common;

use common::*;
use geekofio_store::stop;
use sqlx::PgPool;

const CHECK_IN: &str = "/v0/steward/lease/check-in";
const DECIDE: &str = "/v0/steward/requests/7/decision";

async fn said(server: &Running, path: &str, token: &str) -> (u16, String) {
    let answer = send(server.address, "POST", path, Some(token), b"junk").await;
    let (status, reason) = answer.said();
    (status, reason.to_owned())
}

fn is(status: u16, reason: &str) -> (u16, String) {
    (status, reason.to_owned())
}

#[sqlx::test(migrations = false)]
async fn a_stop_refuses_them_ahead_of_not_built(pool: PgPool) {
    let store = Store::new(&pool, true).await;
    let server = serve(store.people_server(Some(people())).await).await;
    for path in [CHECK_IN, DECIDE] {
        // Never checked in, and then current: neither is a stop.
        assert_eq!(
            said(&server, path, LEASE_HOLDER).await,
            is(501, "no_executor")
        );
    }
    store.check_in().await;
    for path in [CHECK_IN, DECIDE] {
        assert_eq!(
            said(&server, path, LEASE_HOLDER).await,
            is(501, "no_executor")
        );
    }

    stop::stop(&store.steward, None).await.unwrap();

    let review = said(&server, CHECK_IN, LEASE_HOLDER).await;
    assert_eq!(review, is(409, "review_required"));
    assert_eq!(
        said(&server, DECIDE, LEASE_HOLDER).await,
        is(403, "stopped")
    );
    for path in [CHECK_IN, DECIDE] {
        assert_eq!(
            said(&server, path, ROLE_HOLDER).await,
            is(403, "wrong_caller")
        );
    }
}

#[sqlx::test(migrations = false)]
async fn a_lease_that_cannot_be_read_refuses_them_as_unavailable(pool: PgPool) {
    let store = Store::new(&pool, true).await;
    let server = serve(store.people_server(Some(people())).await).await;
    store
        .run("revoke select on geekofio.steward_check_in from geekofio_gateway")
        .await;
    for path in [CHECK_IN, DECIDE] {
        assert_eq!(
            said(&server, path, LEASE_HOLDER).await,
            is(503, "unavailable")
        );
    }
}
