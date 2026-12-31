//! What the database refuses of a kind, attacked with raw SQL.

#[path = "common/ledger.rs"]
mod books;
mod common;

use books::*;
use common::any::{self, ID as ANY};
use common::{code, migrate, session};
use geekofio_store::StoreError;
use sqlx::PgPool;
use sqlx::migrate::MigrateError;

const RESTRICT_VIOLATION: &str = "23001";
const TABLES: [&str; 3] = ["agent_kind", "agent_kind_action", "agent_kind_approval"];
const ROOT: &str = "insert into geekofio.agent (uid, expires_at) values";
const IN_AN_HOUR: &str = "now() + interval '1 hour'";
const NEW_KIND: &str = "
    insert into geekofio.agent_kind (name) values ('new');
    insert into geekofio.agent_kind_action (kind_id, action)
    select id, 'readTask' from geekofio.agent_kind where name = 'new'";
const NEW: &str = "(select id from geekofio.agent_kind where name = 'new')";

/// The kind `any`, approved, and nothing else.
async fn seeded(pool: PgPool) -> Books {
    migrate(&pool).await;
    any::seed(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    Books {
        owner: pool,
        gateway,
        steward,
    }
}

#[sqlx::test(migrations = false)]
async fn an_agent_of_no_kind_cannot_exist(pool: PgPool) {
    let books = seeded(pool).await;
    let none = format!("{ROOT} ('x', {IN_AN_HOUR})");
    let null = format!(
        "insert into geekofio.agent (uid, expires_at, kind_id) values ('x', {IN_AN_HOUR}, null)"
    );
    let unknown = format!(
        "insert into geekofio.agent (uid, expires_at, kind_id) values ('x', {IN_AN_HOUR}, 999)"
    );
    for pool in [&books.steward, &books.owner] {
        refused(pool, none.clone(), NOT_NULL_VIOLATION, None).await;
        refused(pool, null.clone(), NOT_NULL_VIOLATION, None).await;
    }
    let registered = Some("agent_kind_is_registered");
    refused(&books.steward, unknown, FOREIGN_KEY_VIOLATION, registered).await;
    let of_any = format!(
        "insert into geekofio.agent (uid, expires_at, kind_id) values ('x', {IN_AN_HOUR}, {ANY})"
    );
    ok(&books.steward, of_any).await;
    let under = "insert into geekofio.agent (uid, parent_id, expires_at)
                 select 'y', id, expires_at from geekofio.agent";
    refused(&books.gateway, under, NOT_NULL_VIOLATION, None).await;
}

#[sqlx::test(migrations = false)]
async fn a_kinds_list_is_fixed_when_it_is_made(pool: PgPool) {
    let books = seeded(pool).await;
    let add = |kind: &str| {
        format!(
            "insert into geekofio.agent_kind_action (kind_id, action) values ({kind}, 'makeMore')"
        )
    };
    let fixed = Some("agent_kind_action_with_its_kind");
    for pool in [&books.gateway, &books.steward, &books.owner] {
        refused(pool, add(ANY), CHECK_VIOLATION, fixed).await;
    }
    for pool in [&books.gateway, &books.steward] {
        ok(pool, NEW_KIND).await;
        refused(pool, add(NEW), CHECK_VIOLATION, fixed).await;
        // Who made the kind, and when, is the database's to say.
        denied(
            pool,
            "insert into geekofio.agent_kind (name, made_in) values ('other', '1')",
        )
        .await;
        ok(
            &books.owner,
            "alter table geekofio.agent_kind_action disable trigger agent_kind_is_final;
             alter table geekofio.agent_kind disable trigger agent_kind_is_final;
             delete from geekofio.agent_kind_action where action = 'readTask';
             delete from geekofio.agent_kind where name = 'new';
             alter table geekofio.agent_kind_action enable always trigger agent_kind_is_final;
             alter table geekofio.agent_kind enable always trigger agent_kind_is_final",
        )
        .await;
    }
    // A savepoint inside the transaction that makes the kind is still that transaction.
    let saved = format!(
        "begin; insert into geekofio.agent_kind (name) values ('new'); savepoint a;
         {}; commit",
        add(NEW)
    );
    ok(&books.gateway, saved).await;
    // Whatever the owner writes for who made it is written over.
    let chosen = "insert into geekofio.agent_kind (name, made_in) values ('mine', '1');
                  insert into geekofio.agent_kind_action (kind_id, action)
                  select id, 'readTask' from geekofio.agent_kind where name = 'mine'";
    ok(&books.owner, chosen).await;
}

#[sqlx::test(migrations = false)]
async fn a_kind_has_a_plain_name_and_at_least_one_action(pool: PgPool) {
    let books = seeded(pool).await;
    let listed = |name: &str, action: &str| {
        format!(
            "insert into geekofio.agent_kind (name) values ({name});
             insert into geekofio.agent_kind_action (kind_id, action)
             select id, {action} from geekofio.agent_kind where name = {name}"
        )
    };
    let bare = "insert into geekofio.agent_kind (name) values ('bare')";
    let has = Some("agent_kind_has_an_action");
    refused(&books.gateway, bare, CHECK_VIOLATION, has).await;
    refused(&books.owner, bare, CHECK_VIOLATION, has).await;
    for name in ["''", "'a b'", "'á'", "repeat('a', 65)", "E'a\\n'"] {
        let plain = Some("agent_kind_name_plain");
        let sql = listed(name, "'readTask'");
        refused(&books.gateway, sql, CHECK_VIOLATION, plain).await;
    }
    for action in ["''", "'read task'", "'a,b'", "'a1'", "repeat('a', 65)"] {
        let plain = Some("agent_kind_action_plain");
        let sql = listed("'x'", action);
        refused(&books.gateway, sql, CHECK_VIOLATION, plain).await;
    }
    let once = Some("agent_kind_name_once");
    let taken = listed("'any'", "'readTask'");
    refused(&books.gateway, taken, UNIQUE_VIOLATION, once).await;
    ok(&books.gateway, listed("repeat('a', 64)", "repeat('a', 64)")).await;
}

#[sqlx::test(migrations = false)]
async fn no_role_changes_or_removes_a_kind(pool: PgPool) {
    let books = seeded(pool).await;
    let replica = session(&books.owner, "set session_replication_role = replica").await;
    for table in TABLES {
        let column = match table {
            "agent_kind" => "name",
            _ => "kind_id",
        };
        for sql in [
            format!("update geekofio.{table} set {column} = {column}"),
            format!("delete from geekofio.{table}"),
            format!("truncate geekofio.{table} cascade"),
        ] {
            denied(&books.gateway, sql.clone()).await;
            denied(&books.steward, sql.clone()).await;
            refused(&books.owner, sql.clone(), RESTRICT_VIOLATION, None).await;
            refused(&replica, sql, RESTRICT_VIOLATION, None).await;
        }
    }
}

#[sqlx::test(migrations = false)]
async fn only_a_person_approves_a_kind_and_only_a_roots_without_a_request(pool: PgPool) {
    let books = seeded(pool).await;
    ok(&books.gateway, NEW_KIND).await;
    let approve = format!("insert into geekofio.agent_kind_approval (kind_id) values ({NEW})");
    let by_a_person = Some("agent_kind_approval_by_a_person");
    denied(&books.gateway, approve.clone()).await;
    // No root is of the kind, only a proposed subordinate.
    let root = format!(
        "insert into geekofio.agent (uid, expires_at, kind_id) values ('x', {IN_AN_HOUR}, {ANY})"
    );
    ok(&books.steward, root).await;
    let child = format!(
        "insert into geekofio.agent (uid, parent_id, expires_at, kind_id)
         select 'y', id, expires_at, {NEW} from geekofio.agent"
    );
    ok(&books.gateway, child).await;
    refused(
        &books.steward,
        approve.clone(),
        CHECK_VIOLATION,
        by_a_person,
    )
    .await;
    denied(
        &books.steward,
        format!("insert into geekofio.agent_kind_approval (kind_id, request_id) values ({NEW}, 1)"),
    )
    .await;
    // A request that does not exist shows nothing.
    let shown = Some("agent_kind_approval_of_the_list_shown");
    let invented =
        format!("insert into geekofio.agent_kind_approval (kind_id, request_id) values ({NEW}, 1)");
    refused(&books.owner, invented, CHECK_VIOLATION, shown).await;

    let of_new = format!(
        "insert into geekofio.agent (uid, expires_at, kind_id) values ('z', {IN_AN_HOUR}, {NEW})"
    );
    ok(&books.steward, of_new).await;
    // With the column granted by mistake, the trigger still tells the roles apart.
    ok(
        &books.owner,
        "grant insert on geekofio.agent_kind_approval to geekofio_gateway",
    )
    .await;
    refused(
        &books.gateway,
        approve.clone(),
        CHECK_VIOLATION,
        by_a_person,
    )
    .await;
    ok(&books.steward, approve.clone()).await;
    let once = Some("agent_kind_approval_once");
    refused(&books.steward, approve, UNIQUE_VIOLATION, once).await;
}

#[sqlx::test(migrations = false)]
async fn a_database_that_holds_an_agent_is_not_given_kinds(pool: PgPool) {
    ok(&pool, "create schema geekofio_migrations").await;
    let mut before = sqlx::migrate!();
    before.dangerous_set_table_name("geekofio_migrations._sqlx_migrations");
    before.run_to(26, &pool).await.unwrap();
    ok(&pool, format!("{ROOT} ('x', {IN_AN_HOUR})")).await;

    let error = geekofio_store::migrate(&pool).await.unwrap_err();

    let StoreError::Migrate(MigrateError::ExecuteMigration(cause, 27)) = &error else {
        panic!("{error}");
    };
    // object_not_in_prerequisite_state
    assert_eq!(code(cause).as_deref(), Some("55000"), "{cause}");
    assert_eq!(
        cause.as_database_error().map(|e| e.message()),
        Some("0027_kinds requires an empty geekofio.agent")
    );
    ok(
        &pool,
        "alter table geekofio.ledger_account disable trigger user;
         alter table geekofio.agent disable trigger user;
         delete from geekofio.ledger_account where kind = 'agent';
         delete from geekofio.agent;
         alter table geekofio.ledger_account enable trigger user;
         alter table geekofio.agent enable trigger user",
    )
    .await;
    migrate(&pool).await;
}
