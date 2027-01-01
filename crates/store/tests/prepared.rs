//! A server that can prepare a transaction could park a stop's lock past its session, so it
//! runs no agent. These tests need such a server, and do nothing on another.

mod common;

use common::{DAY, check_in, decide, migrate, session};
use geekofio_store::lease::{self, LeaseState};
use geekofio_store::{StoreError, schema, stop};
use sqlx::PgPool;

async fn can_prepare(pool: &PgPool) -> bool {
    let setting: String =
        sqlx::query_scalar("select pg_catalog.current_setting('max_prepared_transactions')")
            .fetch_one(pool)
            .await
            .unwrap();
    let on = setting != "0";
    // CI sets this where it has turned them on, so that the tests cannot pass by skipping.
    if std::env::var_os("REQUIRE_PREPARED_TRANSACTIONS").is_some() {
        assert!(on, "max_prepared_transactions is 0");
    }
    on
}

#[sqlx::test(migrations = false)]
async fn no_agent_runs_and_a_stop_still_works(pool: PgPool) {
    if !can_prepare(&pool).await {
        return;
    }
    migrate(&pool).await;
    let gateway = session(&pool, "set role geekofio_gateway").await;
    let holder = session(&pool, "set role geekofio_role_holder").await;
    check_in(&pool, DAY).await;

    let reading = lease::read(&gateway).await;
    assert!(
        matches!(
            reading.state(),
            LeaseState::Unreadable(StoreError::PreparedTransactions)
        ),
        "{reading:?}"
    );
    assert_eq!(decide(&reading), common::LAPSED);

    let made = stop::stop(&holder, Some("drill")).await.unwrap();
    assert!(made.note_lost.is_none(), "{:?}", made.note_lost);
    let reading = lease::read(&gateway).await;
    assert!(
        matches!(reading.state(), LeaseState::Stopped),
        "{reading:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn the_schema_check_reports_the_setting(pool: PgPool) {
    if !can_prepare(&pool).await {
        return;
    }
    migrate(&pool).await;
    let shipped = schema::Inventory::expected().unwrap();

    let found = schema::check(&pool, &shipped).await.unwrap();

    let found: Vec<_> = found
        .iter()
        .map(|one| (one.kind.as_str(), one.object.as_str(), &one.change))
        .collect();
    assert_eq!(
        found,
        [(
            "setting",
            "max_prepared_transactions for the server",
            &schema::Change::Unexpected
        )]
    );
}
