//! What the two roles cannot do to the ledger.

#[path = "common/ledger.rs"]
mod books;
mod common;

use books::*;
use common::{code, migrate, session};
use geekofio_store::ledger::{self, LedgerError};
use sqlx::PgPool;

/// Micros held by all agents together, which only the steward may raise.
async fn budgets(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "select sum(balance_micros)::int8 from geekofio.ledger_account where kind = 'agent'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = false)]
async fn the_gateway_cannot_mint(pool: PgPool) {
    let books = funded(pool).await;
    let gateway = &books.gateway;
    // Fill the sinks, so that taking from them would not overdraw.
    ok(gateway, insert("cost", "root", "cost", "10")).await;
    ok(
        gateway,
        insert("simulated_pay", "root", "simulated_pay", "10"),
    )
    .await;
    let before = budgets(&books.owner).await;

    denied(gateway, insert("fund", "funding", "root", "1")).await;
    let fund = ledger::fund(gateway, "root", micros(1), "", None).await;
    assert!(
        matches!(&fund, Err(LedgerError::Database(e)) if code(e).as_deref() == Some(PERMISSION_DENIED)),
        "{fund:?}"
    );
    for kind in ["delegate", "return", "cost", "simulated_pay"] {
        for source in SYSTEM {
            let sql = insert(kind, source, "root", "1");
            refused(gateway, sql, CHECK_VIOLATION, Some(ROUTE)).await;
        }
    }
    let negative = insert("cost", "root", "cost", "-1");
    refused(
        gateway,
        negative,
        CHECK_VIOLATION,
        Some("ledger_transaction_amount_positive"),
    )
    .await;
    for sql in [
        "insert into geekofio.ledger_account (agent_uid, balance_micros) values ('rich', 100)",
        "insert into geekofio.ledger_account (kind) values ('funding')",
        "update geekofio.ledger_account set balance_micros = 1000",
    ] {
        denied(gateway, sql).await;
    }
    assert_eq!(budgets(&books.owner).await, before);

    ok(&books.owner, insert("fund", "funding", "root", "1")).await;
    assert_eq!(budgets(&books.owner).await, before + 1);
}

#[sqlx::test(migrations = false)]
async fn the_steward_records_nothing_in_the_ledger(pool: PgPool) {
    let books = funded(pool).await;
    ok(&books.gateway, insert("delegate", "root", "a", "40")).await;

    for (kind, from, to) in [
        ("delegate", "root", "a"),
        ("return", "a", "root"),
        ("cost", "root", "cost"),
        ("simulated_pay", "root", "simulated_pay"),
    ] {
        denied(&books.steward, insert(kind, from, to, "1")).await;
        ok(&books.gateway, insert(kind, from, to, "1")).await;
    }
    denied(
        &books.steward,
        "insert into geekofio.ledger_account (agent_uid) values ('x')",
    )
    .await;
    // Money reaches a top-level agent through an allowance, or by the tables' owner.
    for role in [&books.steward, &books.gateway] {
        denied(role, insert("fund", "funding", "root", "1")).await;
    }
    ok(&books.owner, insert("fund", "funding", "root", "1")).await;
}

#[sqlx::test(migrations = false)]
async fn neither_role_can_change_or_remove_anything(pool: PgPool) {
    let books = funded(pool).await;

    for role in [&books.gateway, &books.steward] {
        for table in ["geekofio.ledger_account", "geekofio.ledger_transaction"] {
            for sql in [
                format!("delete from {table}"),
                format!("truncate {table}"),
                format!("truncate {table} cascade"),
                format!("update {table} set simulated = true"),
                format!("select * from {table} for update"),
                format!("drop table {table} cascade"),
                format!("alter table {table} disable trigger all"),
                format!("alter table {table} drop constraint if exists {OVERDRAW}"),
                format!("create rule quiet as on insert to {table} do instead nothing"),
                format!("select setval('{table}_id_seq', 1)"),
            ] {
                denied(role, sql).await;
            }
        }
        for column in ["balance_micros", "parent_id", "kind", "agent_uid"] {
            denied(
                role,
                format!("update geekofio.ledger_account set {column} = {column}"),
            )
            .await;
        }
        for column in [
            "amount_micros",
            "from_account_id",
            "to_account_id",
            "recorded_at",
        ] {
            denied(
                role,
                format!("update geekofio.ledger_transaction set {column} = {column}"),
            )
            .await;
        }
        for column in ["id", "recorded_at", "simulated"] {
            let value = match column {
                "id" => "99",
                "recorded_at" => "'2000-01-01'",
                _ => "true",
            };
            let sql = format!(
                "insert into geekofio.ledger_transaction
                     ({column}, kind, from_account_id, to_account_id, amount_micros, memo)
                 overriding system value values ({value}, 'cost', 2, 3, 1, '')"
            );
            denied(role, sql).await;
        }
        denied(
            role,
            "insert into geekofio.ledger_account (agent_uid, id) overriding system value
             values ('x', 99)",
        )
        .await;
    }
    // An upsert is an update by another name.
    denied(
        &books.gateway,
        "insert into geekofio.ledger_account (agent_uid) values ('root')
         on conflict (agent_uid) do update set parent_id = null",
    )
    .await;
    assert_eq!(assert_balanced(&books.owner).await, 1);
    assert_eq!(held(&books.owner, "root").await, 100);
}

#[sqlx::test(migrations = false)]
async fn neither_role_can_replace_or_switch_off_a_trigger(pool: PgPool) {
    let books = funded(pool).await;

    for role in [&books.gateway, &books.steward] {
        for function in ["geekofio.ledger_authorise", "geekofio.ledger_apply"] {
            for sql in [
                format!(
                    "create or replace function {function}() returns trigger language plpgsql
                     as $$ begin return new; end $$"
                ),
                format!("drop function {function}() cascade"),
                format!("alter function {function}() rename to other"),
                format!("alter function {function}() set search_path = public"),
                format!("alter function {function}() security invoker"),
            ] {
                denied(role, sql).await;
            }
        }
        denied(role, "set session_replication_role = replica").await;
        denied(
            role,
            "create trigger zz before insert on geekofio.ledger_transaction
             for each row execute function suppress_redundant_updates_trigger()",
        )
        .await;
    }
    ok(&books.gateway, insert("cost", "root", "cost", "1")).await;
    assert_eq!(held(&books.owner, "root").await, 99);
}

#[sqlx::test(migrations = false)]
async fn a_membership_that_is_not_inherited_does_not_fund(pool: PgPool) {
    let books = funded(pool).await;
    // The role lives only inside this transaction, which never commits.
    let mut transaction = books.owner.begin().await.unwrap();
    sqlx::raw_sql(
        "create role ledger_both nologin;
         grant geekofio_gateway to ledger_both;
         grant geekofio_steward to ledger_both with inherit false, set true;
         set local role ledger_both",
    )
    .execute(&mut *transaction)
    .await
    .unwrap();

    for (sql, allowed) in [
        (insert("cost", "root", "cost", "1"), true),
        (insert("fund", "funding", "root", "1"), false),
    ] {
        let result = sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *transaction)
            .await;
        match result {
            Ok(_) => assert!(allowed),
            Err(error) => {
                assert!(!allowed, "{error}");
                assert_eq!(code(&error).as_deref(), Some(PERMISSION_DENIED), "{error}");
            }
        }
    }
}

/// A table of the role's own, shaped like the ledger, to fire the balance trigger from.
const ATTACH: &str = "
    create temp table forged (
        from_account_id bigint, to_account_id bigint, amount_micros bigint, kind text);
    create trigger forged after insert on pg_temp.forged
        for each row execute function geekofio.ledger_apply()
";

/// Default privileges that hand every new function, table and sequence to everyone.
const OPEN_DEFAULTS: &str = "
    do $$ begin create role geekofio_gateway nologin;
    exception when duplicate_object or unique_violation then null; end $$;
    alter default privileges grant all on functions to public, geekofio_gateway, pg_monitor;
    alter default privileges grant all on tables to public, geekofio_gateway, pg_monitor;
    alter default privileges grant all on sequences to public, geekofio_gateway, pg_monitor
";

#[sqlx::test(migrations = false)]
async fn neither_role_can_fire_the_balance_trigger_from_its_own_table(pool: PgPool) {
    migrate(&pool).await;
    assert_cannot_attach(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn default_privileges_do_not_hand_out_the_balance_trigger(pool: PgPool) {
    ok(&pool, OPEN_DEFAULTS).await;
    migrate(&pool).await;
    assert_cannot_attach(&pool).await;
}

async fn assert_cannot_attach(pool: &PgPool) {
    for role in [AS_GATEWAY, AS_STEWARD, "set role pg_monitor"] {
        let session = session(pool, role).await;
        denied(&session, ATTACH).await;
    }
    // The same statements attach for the owner, so it is the privilege that refused.
    ok(pool, ATTACH).await;
}

#[sqlx::test(migrations = false)]
async fn the_triggers_are_the_migrators_and_pin_their_search_path(pool: PgPool) {
    migrate(&pool).await;

    let functions: Vec<(String, bool, Vec<String>, bool, i64)> = sqlx::query_as(
        "select proname::text, prosecdef, proconfig, proowner = current_user::regrole,
                (select count(*) from aclexplode(coalesce(proacl, acldefault('f', proowner))) where grantee <> proowner)
           from pg_proc where pronamespace = 'geekofio'::regnamespace
            and starts_with(proname::text, 'ledger_') order by 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let path = vec!["search_path=pg_catalog, pg_temp".to_owned()];
    assert_eq!(
        functions,
        [
            ("ledger_apply".to_owned(), true, path.clone(), true, 0),
            ("ledger_authorise".to_owned(), false, path.clone(), true, 0),
            // Not a trigger: the gateway calls it, and `roles.rs` names the grant.
            ("ledger_hold_return".to_owned(), true, path.clone(), true, 1),
            ("ledger_receiver_may_act".to_owned(), true, path, true, 0),
        ]
    );

    let strangers: i64 = sqlx::query_scalar(
        "select count(*) from pg_class c, aclexplode(c.relacl) a
          where c.relnamespace = 'geekofio'::regnamespace and a.grantee <> c.relowner
            and c.relname like 'ledger%'
            and (a.grantee = 0 or a.grantee = 'pg_monitor'::regrole or a.privilege_type <> 'SELECT')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(strangers, 0);
}

#[sqlx::test(migrations = false)]
async fn the_triggers_fire_for_a_replica_session(pool: PgPool) {
    let books = funded(pool).await;
    let replica = session(&books.owner, "set session_replication_role = replica").await;

    let sideways = insert("delegate", "a", "c", "1");
    refused(&replica, sideways, CHECK_VIOLATION, Some(ROUTE)).await;
    let over = insert("cost", "root", "cost", "101");
    refused(&replica, over, CHECK_VIOLATION, Some(OVERDRAW)).await;
    ok(&replica, insert("cost", "root", "cost", "1")).await;

    // Foreign keys are off here, so an account can be written under `funding`.
    let under_funding = format!(
        "insert into geekofio.ledger_account (agent_uid, parent_id) values ('x', {})",
        id("funding")
    );
    let registry = Some("ledger_account_follows_the_registry");
    let root = "insert into geekofio.agent (uid, expires_at, kind_id)
         select 'x', now() + interval '1 day', k.id from geekofio.agent_kind k";
    unopened(&books.owner, root).await;
    refused(&replica, under_funding.clone(), CHECK_VIOLATION, registry).await;
    // With the registry's check out of the way, the route still holds.
    ok(
        &books.owner,
        "alter table geekofio.ledger_account disable trigger agent_ledger_account",
    )
    .await;
    ok(&replica, under_funding).await;
    for (kind, from, to) in [("delegate", "funding", "x"), ("return", "x", "funding")] {
        let sql = insert(kind, from, to, "1");
        refused(&replica, sql, CHECK_VIOLATION, Some(ROUTE)).await;
    }
    ok(&replica, insert("delegate", "root", "a", "1")).await;
    ok(&replica, insert("return", "a", "root", "1")).await;
    assert_balanced(&books.owner).await;
}
