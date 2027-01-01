//! What migration 0030 asks of the database, and of the role that runs it.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use agent::*;
use books::*;
use common::any::{self, agents};
use common::{code, migrate, session};
use geekofio_store::{StoreError, ledger};
use sqlx::PgPool;
use sqlx::migrate::MigrateError;

#[sqlx::test(migrations = false)]
async fn a_database_that_holds_a_budget_is_refused(pool: PgPool) {
    ok(&pool, "create schema geekofio_migrations").await;
    let mut before = sqlx::migrate!();
    before.dangerous_set_table_name("geekofio_migrations._sqlx_migrations");
    before.run_to(29, &pool).await.unwrap();
    any::seed(&pool).await;
    ok(&pool, root("boss", false, "now() + interval '1 day'")).await;
    let steward = session(&pool, AS_STEWARD).await;
    ledger::fund(&steward, &text("boss"), micros(1), "", None)
        .await
        .unwrap();

    let error = geekofio_store::migrate(&pool).await.unwrap_err();

    let StoreError::Migrate(MigrateError::ExecuteMigration(cause, 30)) = &error else {
        panic!("{error}");
    };
    // object_not_in_prerequisite_state
    assert_eq!(code(cause).as_deref(), Some("55000"), "{cause}");
    assert_eq!(
        cause.as_database_error().map(|e| e.message()),
        Some(
            "0030_allowances requires a geekofio.ledger_transaction with no budgets; recreate \
             the database"
        )
    );
}

/// A migrator need be no superuser and hold neither role, and the definer functions run as it.
#[sqlx::test(migrations = false)]
async fn allowances_need_no_role_of_their_owners(pool: PgPool) {
    migrate(&pool).await;
    let name = pool.connect_options().get_database().unwrap().to_owned();
    let owner = format!("owner_{}", name.trim_start_matches('_'));
    let owner = &owner[..owner.len().min(60)];
    ok(
        &pool,
        format!(
            "drop schema geekofio, geekofio_migrations cascade;
             drop role if exists {owner};
             create role {owner} nologin;
             grant create on database \"{name}\" to {owner}"
        ),
    )
    .await;
    let migrator = session(&pool, format!("set role {owner}").leak()).await;
    migrate(&migrator).await;
    any::seed(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    agents::create_root(&steward, &uid("boss"), false, tomorrow())
        .await
        .unwrap();
    join(&gateway, "boss", "lead").await;
    ledger::set_cap(&steward, micros(1000)).await.unwrap();
    ledger::set_allowance(&steward, &text("boss"), 100)
        .await
        .unwrap();
    ok(
        &gateway,
        format!(
            "insert into geekofio.agent_allowance (agent_id, monthly_micros)
             select id, 40 from geekofio.agent where uid = '{}'",
            text("lead")
        ),
    )
    .await;
    ok(
        &pool,
        "update geekofio.spending_total set rolled = '-infinity'",
    )
    .await;

    ledger::record_cost(&gateway, &text("lead"), micros(5), "")
        .await
        .unwrap();

    assert_eq!(held(&gateway, &text("boss")).await, 60);
    assert_eq!(held(&gateway, &text("lead")).await, 35);
    assert_balanced(&pool).await;

    migrator.close().await;
    ok(
        &pool,
        format!("drop owned by {owner} cascade; drop role {owner}"),
    )
    .await;
}

/// An owner that holds neither role takes no lock ahead of its insert, so the trigger after it
/// has to take the month's total before any account.
#[sqlx::test(migrations = false)]
async fn an_owners_allowance_takes_the_months_total_before_any_account(pool: PgPool) {
    migrate(&pool).await;
    let name = pool.connect_options().get_database().unwrap().to_owned();
    let owner = format!("owner_{}", name.trim_start_matches('_'));
    let owner = &owner[..owner.len().min(60)];
    ok(
        &pool,
        format!(
            "drop schema geekofio, geekofio_migrations cascade;
             drop role if exists {owner};
             create role {owner} nologin;
             grant create on database \"{name}\" to {owner}"
        ),
    )
    .await;
    let migrator = session(&pool, format!("set role {owner}").leak()).await;
    migrate(&migrator).await;
    any::seed(&pool).await;
    let steward = session(&pool, AS_STEWARD).await;
    agents::create_root(&steward, &uid("boss"), false, tomorrow())
        .await
        .unwrap();
    ledger::set_cap(&steward, micros(1000)).await.unwrap();
    let mut total = pool.begin().await.unwrap();
    sqlx::query("select from geekofio.spending_total for update")
        .execute(&mut *total)
        .await
        .unwrap();
    let set = format!(
        "insert into geekofio.agent_allowance (agent_id, monthly_micros)
         select id, 100 from geekofio.agent where uid = '{}'",
        text("boss")
    );

    let look = async {
        until_blocked(&pool).await;
        let sql = format!(
            "select from geekofio.ledger_account where id = {} for update nowait",
            id(&text("boss"))
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *total)
            .await
            .expect("an account is held while the month's total is waited for");
        total.commit().await.unwrap();
    };
    tokio::join!(ok(&migrator, set), look);

    assert_eq!(held(&pool, &text("boss")).await, 100);
    migrator.close().await;
    ok(
        &pool,
        format!("drop owned by {owner} cascade; drop role {owner}"),
    )
    .await;
}
