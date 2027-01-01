//! What migration 0029 asks of the database and of the role that runs it.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/retire.rs"]
mod tree;

use agent::*;
use books::*;
use common::any::{self, agents};
use common::{code, migrate, session};
use geekofio_store::StoreError;
use sqlx::PgPool;
use sqlx::migrate::MigrateError;
use tree::*;

#[sqlx::test(migrations = false)]
async fn a_database_that_holds_a_retirement_is_refused(pool: PgPool) {
    ok(&pool, "create schema geekofio_migrations").await;
    let mut before = sqlx::migrate!();
    before.dangerous_set_table_name("geekofio_migrations._sqlx_migrations");
    before.run_to(28, &pool).await.unwrap();
    any::seed(&pool).await;
    ok(&pool, root("boss", false, "now() + interval '1 day'")).await;
    ok(&pool, retirement("boss")).await;

    let error = geekofio_store::migrate(&pool).await.unwrap_err();

    let StoreError::Migrate(MigrateError::ExecuteMigration(cause, 29)) = &error else {
        panic!("{error}");
    };
    // object_not_in_prerequisite_state
    assert_eq!(code(cause).as_deref(), Some("55000"), "{cause}");
    assert_eq!(
        cause.as_database_error().map(|e| e.message()),
        Some("0029_retire_cascade requires an empty geekofio.agent_retirement")
    );
    ok(
        &pool,
        "alter table geekofio.agent_retirement disable trigger agent_is_final;
         delete from geekofio.agent_retirement;
         alter table geekofio.agent_retirement enable always trigger agent_is_final",
    )
    .await;
    migrate(&pool).await;
}

/// A migrator need be no superuser and hold neither role, and the definer functions run as it.
#[sqlx::test(migrations = false)]
async fn the_cascade_and_the_sweep_need_no_role_of_their_owners(pool: PgPool) {
    migrate(&pool).await;
    let name = pool.connect_options().get_database().unwrap().to_owned();
    let owner = format!("owner_{}", name.trim_start_matches('_'));
    let owner = &owner[..owner.len().min(60)];
    ok(
        &pool,
        format!(
            "drop schema geekofio, geekofio_migrations cascade;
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
    for agent in ["boss", "other"] {
        let expires = tomorrow();
        agents::create_root(&steward, &uid(agent), false, expires)
            .await
            .unwrap();
    }
    join(&gateway, "boss", "lead").await;
    join(&gateway, "lead", "worker").await;
    for (account, amount) in [("boss", 100), ("other", 100)] {
        let (to, amount) = (text(account), micros(amount));
        geekofio_store::ledger::fund(&migrator, &to, amount, "", None)
            .await
            .unwrap();
    }
    geekofio_store::ledger::delegate(&gateway, &text("boss"), &text("lead"), micros(60), "", None)
        .await
        .unwrap();

    agents::retire(&gateway, &uid("lead")).await.unwrap();
    expire(&pool, "other").await;
    agents::retire_expired(&gateway).await.unwrap();

    assert_eq!(
        retired(&Books {
            owner: pool.clone(),
            gateway: gateway.clone(),
            steward,
        })
        .await,
        pairs(&[
            ("other", "expired"),
            ("lead", "parent"),
            ("worker", "ancestor")
        ])
    );
    assert_eq!(held(&gateway, &text("boss")).await, 100);
    assert_eq!(held(&gateway, &text("other")).await, 0);
    assert_balanced(&pool).await;

    migrator.close().await;
    ok(
        &pool,
        format!("drop owned by {owner} cascade; drop role {owner}"),
    )
    .await;
}
