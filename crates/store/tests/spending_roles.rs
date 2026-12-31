//! Neither role can get around the cap.

#[path = "common/ledger.rs"]
mod books;
mod common;

use books::*;
use common::{migrate, session};
use geekofio_store::ledger::{self, LedgerError};
use sqlx::PgPool;

const TABLES: [&str; 2] = ["geekofio.spending_cap", "geekofio.spending_total"];
const FUNCTIONS: [&str; 4] = [
    "geekofio.spending_cap_allowances",
    "geekofio.spending_cap_lock",
    "geekofio.spending_cap_apply",
    "geekofio.spending_enforce",
];
const EXCEEDED: &str = "spending_cap_not_exceeded";

/// `root` holds 100 micros and the cap is 10.
async fn capped(pool: PgPool) -> Books {
    let books = funded(pool).await;
    cap(&books, 10).await;
    books
}

async fn assert_unmoved(books: &Books) {
    let spending = ledger::spending(&books.gateway).await.unwrap();
    assert_eq!((spending.cap_micros, spending.spent_micros), (10, 0));
    assert_eq!(assert_balanced(&books.owner).await, 1);
    ok(&books.gateway, insert("cost", "root", "cost", "10")).await;
}

#[sqlx::test(migrations = false)]
async fn only_the_steward_sets_a_cap_and_neither_role_writes_the_total(pool: PgPool) {
    let books = capped(pool).await;
    let set = "insert into geekofio.spending_cap (micros) values (1000)";

    denied(&books.gateway, set).await;
    let refusal = ledger::set_cap(&books.gateway, micros(1000)).await;
    assert!(
        matches!(&refusal, Err(LedgerError::Database(e)) if common::code(e).as_deref() == Some(PERMISSION_DENIED)),
        "{refusal:?}"
    );
    for role in [&books.gateway, &books.steward] {
        for table in TABLES {
            for sql in [
                format!("delete from {table}"),
                format!("truncate {table}"),
                format!("select * from {table} for update"),
                format!("select * from {table} for share"),
                format!("drop table {table} cascade"),
                format!("alter table {table} disable trigger all"),
                format!("create rule quiet as on insert to {table} do instead nothing"),
            ] {
                denied(role, sql).await;
            }
            // A table lock that shuts out writers takes more than the right to read.
            let mut transaction = role.begin().await.unwrap();
            let lock = format!("lock table {table} in exclusive mode");
            let error = sqlx::raw_sql(sqlx::AssertSqlSafe(lock))
                .execute(&mut *transaction)
                .await
                .unwrap_err();
            assert_eq!(common::code(&error).as_deref(), Some(PERMISSION_DENIED));
            transaction.rollback().await.unwrap();
        }
        for sql in [
            "update geekofio.spending_cap set micros = 1000",
            "update geekofio.spending_total set cap_micros = 1000",
            "update geekofio.spending_total set total_micros = 0",
            "update geekofio.spending_total set month = now()",
            "insert into geekofio.spending_total (month, total_micros) values (now(), 0)",
            "insert into geekofio.spending_cap (id, micros) overriding system value values (99, 1)",
            "insert into geekofio.spending_cap (set_at, micros) values (now(), 1)",
            "select setval('geekofio.spending_cap_id_seq', 1)",
        ] {
            denied(role, sql).await;
        }
    }
    assert_unmoved(&books).await;
    ok(&books.steward, set).await;
    assert_eq!(
        ledger::spending(&books.gateway).await.unwrap().cap_micros,
        1000
    );
}

#[sqlx::test(migrations = false)]
async fn the_steward_cannot_record_a_cost(pool: PgPool) {
    let books = capped(pool).await;

    denied(&books.steward, insert("cost", "root", "cost", "1")).await;
    // The role is judged before the cap.
    denied(&books.steward, insert("cost", "root", "cost", "11")).await;
    assert_unmoved(&books).await;
}

#[sqlx::test(migrations = false)]
async fn no_shape_of_insert_gets_past_the_cap(pool: PgPool) {
    let books = capped(pool).await;
    let gateway = &books.gateway;
    let over = insert("cost", "root", "cost", "11");
    let (root, sink) = (id("root"), id("cost"));
    let into = "insert into geekofio.ledger_transaction
                    (kind, from_account_id, to_account_id, amount_micros, memo)";

    for sql in [
        over.clone(),
        format!("{over} on conflict do nothing"),
        format!("{into} select 'cost', {root}, {sink}, 11, ''"),
        format!("with paid as ({over} returning id) select * from paid"),
    ] {
        refused(gateway, sql, CHECK_VIOLATION, Some(EXCEEDED)).await;
    }

    let mut connection = gateway.acquire().await.unwrap();
    let ids: (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!("select {root}, {sink}")))
        .fetch_one(&mut *connection)
        .await
        .unwrap();
    let mut copy = connection
        .copy_in_raw(
            "copy geekofio.ledger_transaction
                 (kind, from_account_id, to_account_id, amount_micros, memo) from stdin",
        )
        .await
        .unwrap();
    copy.send(format!("cost\t{}\t{}\t11\tcopied\n", ids.0, ids.1).into_bytes())
        .await
        .unwrap();
    let error = copy.finish().await.unwrap_err();
    let named = error.as_database_error().and_then(|e| e.constraint());
    assert_eq!(named, Some(EXCEEDED), "{error}");
    drop(connection);

    // Another spelling of the kind, or another kind into the sink, is on no route.
    for kind in [
        "Cost",
        "cost ",
        "refund",
        "simulated_pay",
        "delegate",
        "return",
    ] {
        let sql = insert(kind, "root", "cost", "11");
        refused(gateway, sql, CHECK_VIOLATION, Some(ROUTE)).await;
    }
    for (column, value) in [("recorded_at", "'2000-01-01'"), ("id", "99")] {
        let sql = format!(
            "insert into geekofio.ledger_transaction
                 ({column}, kind, from_account_id, to_account_id, amount_micros, memo)
             overriding system value values ({value}, 'cost', {root}, {sink}, 1, '')"
        );
        denied(gateway, sql).await;
    }
    assert_unmoved(&books).await;
}

#[sqlx::test(migrations = false)]
async fn neither_role_can_replace_or_switch_off_the_triggers(pool: PgPool) {
    let books = capped(pool).await;

    for role in [&books.gateway, &books.steward] {
        for function in FUNCTIONS {
            for sql in [
                format!(
                    "create or replace function {function}() returns trigger language plpgsql
                     as $$ begin return new; end $$"
                ),
                format!("drop function {function}() cascade"),
                format!("alter function {function}() rename to other"),
                format!("alter function {function}() set search_path = public"),
            ] {
                denied(role, sql).await;
            }
        }
        for sql in [
            "set session_replication_role = replica",
            "alter table geekofio.ledger_transaction disable trigger spending_enforce",
            "drop trigger spending_enforce on geekofio.ledger_transaction",
            "create trigger zz before insert on geekofio.spending_cap
             for each row execute function suppress_redundant_updates_trigger()",
        ] {
            denied(role, sql).await;
        }
    }
    assert_unmoved(&books).await;
}

#[sqlx::test(migrations = false)]
async fn neither_role_can_fire_the_functions_from_its_own_table(pool: PgPool) {
    migrate(&pool).await;
    let attach = |function: &str| {
        format!(
            "create temp table forged (kind text, amount_micros bigint, micros bigint,
                 recorded_at timestamptz);
             create trigger forged before insert on pg_temp.forged
                 for each row execute function {function}()"
        )
    };

    for function in FUNCTIONS {
        for role in [AS_GATEWAY, AS_STEWARD, "set role pg_monitor"] {
            denied(&session(&pool, role).await, attach(function)).await;
        }
        // The same statements attach for the owner, so it is the privilege that refused.
        let mut transaction = pool.begin().await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(attach(function)))
            .execute(&mut *transaction)
            .await
            .unwrap();
        transaction.rollback().await.unwrap();
    }
}

#[sqlx::test(migrations = false)]
async fn the_functions_and_triggers_are_fixed(pool: PgPool) {
    migrate(&pool).await;

    let functions: Vec<(String, bool, Vec<String>, bool, i64)> = sqlx::query_as(
        "select proname::text, prosecdef, proconfig, proowner = current_user::regrole,
                (select count(*) from aclexplode(coalesce(proacl, acldefault('f', proowner)))
                  where grantee <> proowner)
           from pg_proc where pronamespace = 'geekofio'::regnamespace
            and starts_with(proname::text, 'spending_') order by 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let path = vec!["search_path=pg_catalog, pg_temp".to_owned()];
    assert_eq!(
        functions,
        [
            "spending_cap_allowances",
            "spending_cap_apply",
            "spending_cap_lock",
            "spending_enforce"
        ]
        .map(|name| (name.to_owned(), true, path.clone(), true, 0))
    );

    let triggers: Vec<(String, String)> = sqlx::query_as(
        "select tgname::text, tgenabled::text from pg_trigger
          where starts_with(tgname::text, 'spending_') order by 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        triggers,
        [
            "spending_cap_apply",
            "spending_cap_cover",
            "spending_cap_lock",
            "spending_enforce"
        ]
        .map(|name| (name.to_owned(), "A".to_owned()))
    );
}
