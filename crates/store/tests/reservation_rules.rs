//! What the database itself holds to for reservations: the roles, the rows, the month and the
//! clock.

#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/reservation.rs"]
mod held_for;

use books::*;
use common::session;
use geekofio_store::ledger::{self, LedgerError};
use geekofio_store::reservation::{ReservationError, ReservationId};
use held_for::*;
use sqlx::{AssertSqlSafe, PgPool};

const RESTRICT_VIOLATION: &str = "23001";
const SETTLES: &str = "ledger_transaction_settles";

/// Replaces the built-in clock in this test's own database with a table the test sets.
const CLOCK: &str = "
    create table public.fake_clock (at timestamptz not null);
    insert into public.fake_clock values ('2100-01-31 23:59:00+00');
    grant select on public.fake_clock to public;
    alter function pg_catalog.clock_timestamp() rename to clock_timestamp_built_in;
    create function pg_catalog.clock_timestamp() returns timestamptz
      language sql as $$ select at from public.fake_clock $$
";

fn raw_reservation(account: &str, token: &str, amount: &str) -> String {
    format!(
        "insert into geekofio.model_reservation (account_id, token, amount_micros)
         values ({account}, {token}, {amount})"
    )
}

fn raw_settlement(reservation: i64, amount: i64) -> String {
    format!(
        "insert into geekofio.model_settlement (reservation_id, amount_micros)
         values ({reservation}, {amount})"
    )
}

fn raw_cost(kind: &str, from: &str, to: &str, amount: i64, reservation: i64) -> String {
    insert(kind, from, to, &amount.to_string())
        .replace("memo)", "memo, reservation_id)")
        .replace("'raw')", &format!("'raw', {reservation})"))
}

const TOKEN: &str = "pg_catalog.decode('000102030405060708090a0b0c0d0e0f', 'hex')";

async fn at(books: &Books, time: &str) {
    ok(
        &books.owner,
        format!("update public.fake_clock set at = '{time}'"),
    )
    .await;
}

/// `root` and `other` hold 1000 each, the cap is 100, and it is late January 2100.
async fn january(pool: PgPool) -> Books {
    let books = two(tree(pool).await, 1000, 100).await;
    ok(&books.owner, CLOCK).await;
    keep_balances(&books.owner).await;
    books
}

/// What the total's row holds: the month, what is recorded in it and what is reserved.
async fn totals(books: &Books) -> (String, i64, i64) {
    sqlx::query_as(
        "select to_char(month at time zone 'UTC', 'YYYY-MM'), total_micros, reserved_micros
           from geekofio.spending_total",
    )
    .fetch_one(&books.owner)
    .await
    .unwrap()
}

async fn stamp(books: &Books, sql: String) -> String {
    sqlx::query_scalar(AssertSqlSafe(sql))
        .fetch_one(&books.owner)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_reservation_of_an_earlier_month_stays_counted(pool: PgPool) {
    let books = january(pool).await;
    ledger::record_cost(&books.gateway, "root", micros(10), "")
        .await
        .unwrap();
    let id = reserve(&books.gateway, "root", 60).await.unwrap();

    at(&books, "2100-02-01 00:00:00+00").await;

    assert_eq!(spent(&books).await, 60);
    assert_over_cap(reserve(&books.gateway, "other", 41).await);
    let cost = ledger::record_cost(&books.gateway, "other", micros(41), "").await;
    assert!(matches!(cost, Err(LedgerError::CapExceeded)), "{cost:?}");
    reserve(&books.gateway, "other", 40).await.unwrap();
    settle(&books.gateway, id, 60).await.unwrap();
    assert_eq!(totals(&books).await, ("2100-02".to_owned(), 60, 40));
    assert_eq!(spent(&books).await, 100);

    at(&books, "2100-03-01 00:00:00+00").await;
    assert_eq!(spent(&books).await, 40);
}

#[sqlx::test(migrations = false)]
async fn a_clock_behind_refuses_a_reservation_and_records_a_settlement(pool: PgPool) {
    let books = january(pool).await;
    let id = reserve(&books.gateway, "root", 20).await.unwrap();
    at(&books, "2100-02-01 00:00:00+00").await;
    ledger::record_cost(&books.gateway, "root", micros(30), "")
        .await
        .unwrap();
    at(&books, "2100-01-31 23:59:00+00").await;

    let behind = reserve(&books.gateway, "root", 1).await;
    assert!(
        matches!(behind, Err(ReservationError::Ledger(LedgerError::Time))),
        "{behind:?}"
    );
    settle(&books.gateway, id, 25).await.unwrap();

    assert_eq!(totals(&books).await, ("2100-02".to_owned(), 55, 0));
}

#[sqlx::test(migrations = false)]
async fn a_reservation_that_waits_into_the_next_month_is_judged_there(pool: PgPool) {
    let books = january(pool).await;
    ledger::record_cost(&books.gateway, "root", micros(90), "")
        .await
        .unwrap();
    let callers = pool_of(&books.owner, AS_GATEWAY, 2).await;
    let mut first = callers.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(insert("cost", "root", "cost", "10")))
        .execute(&mut *first)
        .await
        .unwrap();
    // Refused in January, which is full.
    let second = reserve(&callers, "other", 100);
    let turn = async {
        until_blocked(&books.owner).await;
        at(&books, "2100-02-01 00:00:05+00").await;
        first.commit().await.unwrap();
    };
    let (second, ()) = tokio::join!(second, turn);

    let id = second.unwrap();
    let reserved = format!(
        "select to_char(reserved_at at time zone 'UTC', 'MM-DD HH24:MI:SS')
           from geekofio.model_reservation where id = {}",
        id.0
    );
    assert_eq!(stamp(&books, reserved).await, "02-01 00:00:05");
}

#[sqlx::test(migrations = false)]
async fn a_settlement_is_stamped_after_its_wait(pool: PgPool) {
    let books = january(pool).await;
    let id = reserve(&books.gateway, "root", 10).await.unwrap();
    let callers = pool_of(&books.owner, AS_GATEWAY, 2).await;
    let mut first = callers.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(insert("cost", "root", "cost", "10")))
        .execute(&mut *first)
        .await
        .unwrap();
    let second = settle(&callers, id, 10);
    let turn = async {
        until_blocked(&books.owner).await;
        at(&books, "2100-02-01 00:00:05+00").await;
        first.commit().await.unwrap();
    };
    let (second, ()) = tokio::join!(second, turn);
    second.unwrap();

    for table in ["model_settlement", "ledger_transaction"] {
        let column = if table == "model_settlement" {
            "settled_at"
        } else {
            "recorded_at"
        };
        let written = format!(
            "select to_char(max({column}) at time zone 'UTC', 'MM-DD HH24:MI:SS')
               from geekofio.{table}"
        );
        assert_eq!(stamp(&books, written).await, "02-01 00:00:05", "{table}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_malformed_row_is_refused(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;
    let gateway = &books.gateway;
    let root = id("root");
    for (account, token, amount, constraint) in [
        (&root, TOKEN, "0", "model_reservation_amount_positive"),
        (&root, TOKEN, "-1", "model_reservation_amount_positive"),
        (&root, "'\\x00'", "1", "model_reservation_token_length"),
        (&id("cost"), TOKEN, "1", "model_reservation_of_an_agent"),
        (&id("funding"), TOKEN, "1", "model_reservation_of_an_agent"),
        (
            &"999".to_owned(),
            TOKEN,
            "1",
            "model_reservation_of_an_agent",
        ),
    ] {
        let sql = raw_reservation(account, token, amount);
        refused(gateway, sql, CHECK_VIOLATION, Some(constraint)).await;
    }
    let null = raw_reservation(&root, TOKEN, "null");
    refused(
        gateway,
        null,
        CHECK_VIOLATION,
        Some("spending_cap_not_exceeded"),
    )
    .await;

    let open = reserve(gateway, "root", 1).await.unwrap().0;
    refused(
        gateway,
        raw_settlement(open, -1),
        CHECK_VIOLATION,
        Some("model_settlement_amount_not_negative"),
    )
    .await;
    let long = format!(
        "insert into geekofio.model_settlement (reservation_id, amount_micros, model)
         values ({open}, 1, repeat('m', 101))"
    );
    refused(
        gateway,
        long,
        CHECK_VIOLATION,
        Some("model_settlement_model_short"),
    )
    .await;
    assert_eq!(spent(&books).await, 1);
}

#[sqlx::test(migrations = false)]
async fn the_triggers_fire_in_a_replica_session(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;
    let open = reserve(&books.gateway, "root", 10).await.unwrap().0;
    let replica = session(&books.owner, "set session_replication_role = replica").await;

    let over = raw_reservation(&id("root"), TOKEN, "91");
    refused(
        &replica,
        over,
        CHECK_VIOLATION,
        Some("spending_cap_not_exceeded"),
    )
    .await;
    refused(
        &replica,
        raw_settlement(999, 1),
        FOREIGN_KEY_VIOLATION,
        Some("model_settlement_of_a_reservation"),
    )
    .await;
    let forged = raw_cost("cost", "root", "cost", 1, open);
    refused(&replica, forged, CHECK_VIOLATION, Some(SETTLES)).await;
    for table in ["model_reservation", "model_settlement"] {
        let sql = format!("truncate geekofio.{table} cascade");
        refused(&replica, sql, RESTRICT_VIOLATION, None).await;
    }

    ok(&replica, raw_reservation(&id("root"), TOKEN, "5")).await;
    assert_eq!(spent(&books).await, 15);
    ok(&replica, raw_settlement(open, 3)).await;
    assert_eq!(spent(&books).await, 8);
    assert_eq!(held(&books.gateway, "root").await, 92);
}

#[sqlx::test(migrations = false)]
async fn a_cost_skips_the_cap_only_for_the_settlement_that_asks_for_it(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;
    let gateway = &books.gateway;
    let open = reserve(gateway, "root", 10).await.unwrap().0;
    let freed = reserve(gateway, "root", 10).await.unwrap().0;
    let done = reserve(gateway, "root", 10).await.unwrap();
    settle(gateway, ReservationId(freed), 0).await.unwrap();
    settle(gateway, done, 10).await.unwrap();
    reserve(gateway, "other", 1).await.unwrap();

    // Also in the amount and from the account that another reservation was settled with.
    for (reservation, amount) in [(open, 500), (open, 10), (freed, 500), (999, 500)] {
        let forged = raw_cost("cost", "root", "cost", amount, reservation);
        refused(gateway, forged, CHECK_VIOLATION, Some(SETTLES)).await;
    }
    let again = raw_cost("cost", "root", "cost", 10, done.0);
    refused(
        gateway,
        again,
        UNIQUE_VIOLATION,
        Some("ledger_transaction_settles_once"),
    )
    .await;

    // A settlement that has not been charged, which only the owner can leave behind.
    let trigger = "trigger model_settlement_charge";
    let table = "alter table geekofio.model_settlement";
    ok(&books.owner, format!("{table} disable {trigger}")).await;
    ok(gateway, raw_settlement(open, 5)).await;
    for (kind, from, to, amount) in [
        ("cost", "other", "cost", 5),
        ("cost", "root", "cost", 6),
        ("cost", "root", "cost", 4),
    ] {
        let forged = raw_cost(kind, from, to, amount, open);
        refused(gateway, forged, CHECK_VIOLATION, Some(SETTLES)).await;
    }
    let pay = raw_cost("simulated_pay", "root", "simulated_pay", 5, open);
    refused(
        gateway,
        pay,
        CHECK_VIOLATION,
        Some("ledger_transaction_only_a_cost_settles"),
    )
    .await;
    ok(gateway, raw_cost("cost", "root", "cost", 5, open)).await;
}

#[sqlx::test(migrations = false)]
async fn a_settlement_that_cannot_be_charged_is_not_taken(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;
    let open = reserve(&books.gateway, "root", 10).await.unwrap();
    ok(
        &books.owner,
        "alter table geekofio.ledger_account disable trigger agent_ledger_account_is_final;
         alter table geekofio.ledger_account drop constraint ledger_account_kind;
         update geekofio.ledger_account set kind = 'gone' where kind = 'cost'",
    )
    .await;

    refused(
        &books.gateway,
        raw_settlement(open.0, 5),
        CHECK_VIOLATION,
        Some("model_settlement_charged"),
    )
    .await;

    assert_eq!(spent(&books).await, 10);
}

#[sqlx::test(migrations = false)]
async fn only_the_gateway_writes_and_nobody_changes_a_row(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;
    let open = reserve(&books.gateway, "root", 10).await.unwrap().0;
    let done = reserve(&books.gateway, "root", 10).await.unwrap();
    settle(&books.gateway, done, 5).await.unwrap();
    let auditor = session(&books.owner, "set role geekofio_auditor").await;

    for role in [&books.steward, &auditor] {
        denied(role, raw_reservation("1", TOKEN, "1")).await;
        denied(role, raw_settlement(open, 0)).await;
    }
    for table in ["model_reservation", "model_settlement"] {
        let sql = format!("select * from geekofio.{table}");
        ok(&books.steward, sql.clone()).await;
        denied(&auditor, sql).await;
    }
    denied(&auditor, "select * from geekofio.model_excess").await;
    let gateway = &books.gateway;
    for sql in [
        "insert into geekofio.model_reservation (id, account_id, token, amount_micros)
         overriding system value values (99, 1, '\\x00', 1)",
        "insert into geekofio.model_reservation (reserved_at) values (now())",
        "insert into geekofio.model_settlement (reservation_id, settled_at) values (1, now())",
    ] {
        denied(gateway, sql).await;
    }
    for (table, column) in [
        ("model_reservation", "amount_micros"),
        ("model_settlement", "amount_micros"),
    ] {
        for sql in [
            format!("update geekofio.{table} set {column} = 0"),
            format!("delete from geekofio.{table}"),
            format!("truncate geekofio.{table}"),
        ] {
            denied(gateway, sql.clone()).await;
            // Each is referred to, so only a cascading truncate gets as far as the trigger.
            let sql = if sql.starts_with("truncate") {
                format!("{sql} cascade")
            } else {
                sql
            };
            refused(&books.owner, sql, RESTRICT_VIOLATION, None).await;
        }
    }
    denied(
        gateway,
        "update geekofio.ledger_account set reserved_micros = 0",
    )
    .await;
    denied(
        gateway,
        "update geekofio.ledger_account set overrun_micros = 100",
    )
    .await;
    denied(
        gateway,
        "update geekofio.spending_total set reserved_micros = 0",
    )
    .await;
    assert_eq!(spent(&books).await, 15);
}

/// What no role can write is checked against the owner's mistakes too.
#[sqlx::test(migrations = false)]
async fn no_held_amount_goes_below_nothing(pool: PgPool) {
    let books = tree(pool).await;
    for (table, column, constraint) in [
        (
            "spending_total",
            "reserved_micros",
            "spending_total_reserved_not_negative",
        ),
        (
            "ledger_account",
            "reserved_micros",
            "ledger_account_reserved_not_negative",
        ),
        (
            "ledger_account",
            "overrun_micros",
            "ledger_account_overrun_not_negative",
        ),
    ] {
        let sql = format!("update geekofio.{table} set {column} = -1");
        refused(&books.owner, sql, CHECK_VIOLATION, Some(constraint)).await;
    }
}

#[sqlx::test(migrations = false)]
async fn the_functions_and_triggers_are_fixed(pool: PgPool) {
    common::migrate(&pool).await;

    let functions: Vec<(String, bool, Vec<String>, i64)> = sqlx::query_as(
        "select proname::text, prosecdef, proconfig,
                (select count(*) from aclexplode(coalesce(proacl, acldefault('f', proowner)))
                  where grantee <> proowner)
           from pg_proc where pronamespace = 'geekofio'::regnamespace
            and (starts_with(proname::text, 'model_') or proname = 'settlement_asks') order by 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let path = vec!["search_path=pg_catalog, pg_temp".to_owned()];
    assert_eq!(
        functions,
        [
            ("model_await_retirements", true),
            ("model_close_allowed", true),
            ("model_close_settle", true),
            ("model_excess_allowed", true),
            ("model_excess_charge", false),
            ("model_reservation_allowed", true),
            ("model_reservation_hold", true),
            ("model_send_up", true),
            ("model_settlement_allowed", true),
            ("model_settlement_charge", false),
            ("model_settlement_release", true),
            ("model_settlement_unspent", true),
            ("settlement_asks", false),
        ]
        .map(|(name, definer)| (name.to_owned(), definer, path.clone(), 0))
    );

    let triggers: Vec<(String, String)> = sqlx::query_as(
        "select tgname::text, tgenabled::text from pg_trigger
          where starts_with(tgname::text, 'model_') or tgname = 'settlement_asks'
          order by 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        triggers,
        [
            "model_close_after_retirements",
            "model_close_allowed",
            "model_close_is_final",
            "model_close_settle",
            "model_excess_after_retirements",
            "model_excess_allowed",
            "model_excess_charge",
            "model_excess_is_final",
            "model_excess_return",
            "model_reservation_allowed",
            "model_reservation_hold",
            "model_reservation_is_final",
            "model_settlement_after_retirements",
            "model_settlement_allowed",
            "model_settlement_apply",
            "model_settlement_charge",
            "model_settlement_is_final",
            "model_settlement_return",
            "model_settlement_unspent",
            "settlement_asks",
        ]
        .map(|name| (name.to_owned(), "A".to_owned()))
    );
}
