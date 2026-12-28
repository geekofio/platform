//! Every agent's account is for a registered agent and sits where the registry puts it.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use agent::*;
use books::*;
use common::{migrate, session};
use geekofio_store::StoreError;
use geekofio_store::ledger::{self, Account, LedgerError};
use sqlx::PgPool;
use sqlx::migrate::MigrateError;

const RESTRICT_VIOLATION: &str = "23001";
const FOLLOWS: Option<&str> = Some("ledger_account_follows_the_registry");

fn account(name: &str, parent: Option<&str>) -> String {
    let parent = parent.map_or("null".to_owned(), |parent| {
        format!(
            "(select id from geekofio.ledger_account where agent_uid = '{}')",
            text(parent)
        )
    });
    format!(
        "insert into geekofio.ledger_account (agent_uid, parent_id) values ('{}', {parent})",
        text(name)
    )
}

/// `org` with accounts for everyone above `worker`, and for `peer` and `other`.
async fn accounts(pool: PgPool) -> Books {
    let books = org(pool).await;
    for name in ["boss", "lead", "peer", "other"] {
        ledger::open_account(&books.gateway, &text(name))
            .await
            .unwrap();
    }
    books
}

#[sqlx::test(migrations = false)]
async fn an_account_takes_its_parent_from_the_registry(pool: PgPool) {
    let books = accounts(pool).await;
    ledger::open_account(&books.gateway, &text("worker"))
        .await
        .unwrap();

    let parents: Vec<(String, Option<String>)> = sqlx::query_as(
        "select c.agent_uid, p.agent_uid from geekofio.ledger_account c
           left join geekofio.ledger_account p on p.id = c.parent_id
          where c.kind = 'agent' order by c.id",
    )
    .fetch_all(&books.owner)
    .await
    .unwrap();
    let row = |name: &str, parent: Option<&str>| (text(name), parent.map(text));
    assert_eq!(
        parents,
        [
            row("boss", None),
            row("lead", Some("boss")),
            row("peer", Some("boss")),
            row("other", None),
            row("worker", Some("lead")),
        ]
    );
}

#[sqlx::test(migrations = false)]
async fn an_account_that_disagrees_with_the_registry_is_refused(pool: PgPool) {
    let books = accounts(pool).await;
    let replica = session(
        &books.owner,
        "set session_replication_role = replica; set role geekofio_gateway",
    )
    .await;
    ok(
        &books.steward,
        root("third", false, "now() + interval '1 hour'"),
    )
    .await;

    for gateway in [&books.gateway, &replica] {
        for (name, parent) in [
            ("worker", Some("peer")),
            ("worker", Some("boss")),
            ("worker", Some("other")),
            ("worker", None),
            ("third", Some("boss")),
        ] {
            refused(gateway, account(name, parent), CHECK_VIOLATION, FOLLOWS).await;
        }
    }
    ok(&replica, account("worker", Some("lead"))).await;
    ok(&books.gateway, account("third", None)).await;
}

#[sqlx::test(migrations = false)]
async fn an_unregistered_agent_has_no_account(pool: PgPool) {
    let books = accounts(pool).await;
    let replica = session(
        &books.owner,
        "set session_replication_role = replica; set role geekofio_gateway",
    )
    .await;

    let registered = Some("ledger_account_agent_is_registered");
    refused(
        &books.gateway,
        account("ghost", None),
        FOREIGN_KEY_VIOLATION,
        registered,
    )
    .await;
    for parent in [None, Some("lead")] {
        refused(&replica, account("ghost", parent), CHECK_VIOLATION, FOLLOWS).await;
    }
    let api = ledger::open_account(&books.gateway, &text("ghost")).await;
    assert!(matches!(api, Err(LedgerError::Unregistered)), "{api:?}");
    let missing = ledger::balance(&books.gateway, Account::Agent(&text("ghost"))).await;
    assert!(
        matches!(missing, Err(LedgerError::UnknownAccount)),
        "{missing:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn even_the_owner_cannot_change_an_account_or_remove_its_agent(pool: PgPool) {
    let books = accounts(pool).await;
    let replica = session(&books.owner, "set session_replication_role = replica").await;
    ok(
        &books.steward,
        root("third", false, "now() + interval '1 hour'"),
    )
    .await;
    let account_of = |name: &str| {
        format!(
            "(select id from geekofio.ledger_account where agent_uid = '{}')",
            text(name)
        )
    };

    for owner in [&books.owner, &replica] {
        // `boss` has accounts under it, which renaming or removing it would strand.
        for change in [
            format!("set agent_uid = '{}'", text("third")),
            format!("set parent_id = {}", account_of("other")),
            "set kind = 'cost'".to_owned(),
            "set id = default".to_owned(),
        ] {
            let sql = format!(
                "update geekofio.ledger_account {change} where id = {}",
                account_of("boss")
            );
            refused(owner, sql, RESTRICT_VIOLATION, None).await;
        }
        for sql in [
            format!(
                "delete from geekofio.ledger_account where id = {}",
                account_of("boss")
            ),
            "truncate geekofio.ledger_account cascade".to_owned(),
        ] {
            refused(owner, sql, RESTRICT_VIOLATION, None).await;
        }
        ok(
            owner,
            "update geekofio.ledger_account set balance = balance",
        )
        .await;
    }
    ok(
        &books.owner,
        "alter table geekofio.agent disable trigger agent_is_final",
    )
    .await;
    // `peer` has no agent under it, so only its account refers to it.
    let remove = format!(
        "alter table geekofio.agent_activation disable trigger agent_is_final;
         delete from geekofio.agent_activation where agent_id = {};
         delete from geekofio.agent where uid = '{}'",
        agent_id("peer"),
        text("peer")
    );
    let registered = Some("ledger_account_agent_is_registered");
    refused(&books.owner, remove, FOREIGN_KEY_VIOLATION, registered).await;
}

#[sqlx::test(migrations = false)]
async fn an_account_older_than_the_registry_stops_its_migration_by_name(pool: PgPool) {
    // A database that stopped at 0004, with its record where `migrate` keeps it.
    ok(&pool, "create schema geekofio_migrations").await;
    let mut before = sqlx::migrate!();
    before.dangerous_set_table_name("geekofio_migrations._sqlx_migrations");
    before.run_to(4, &pool).await.unwrap();
    ok(&pool, account("early", None)).await;

    let error = geekofio_store::migrate(&pool).await.unwrap_err();

    let StoreError::Migrate(MigrateError::ExecuteMigration(cause, 5)) = &error else {
        panic!("{error}");
    };
    // object_not_in_prerequisite_state
    assert_eq!(common::code(cause).as_deref(), Some("55000"), "{cause}");
    assert_eq!(
        cause.as_database_error().map(|e| e.message()),
        Some("0005 needs geekofio.ledger_account to hold no agent accounts")
    );
    ok(
        &pool,
        "delete from geekofio.ledger_account where kind = 'agent'",
    )
    .await;
    migrate(&pool).await;
}
