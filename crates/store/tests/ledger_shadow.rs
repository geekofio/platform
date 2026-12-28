//! Look-alike tables, functions, operators and types change nothing.

#[path = "common/ledger.rs"]
mod books;
mod common;

use books::*;
use common::{check_in, session};
use geekofio_store::ledger::{self, Account};
use sqlx::PgPool;

const LEASE_MIGRATION: &str = include_str!("../migrations/0001_lease.sql");
const LEDGER_MIGRATION: &str = include_str!("../migrations/0003_ledger.sql");
const AGENT_MIGRATION: &str = include_str!("../migrations/0005_agents.sql");
const CAP_MIGRATION: &str = include_str!("../migrations/0010_spending_cap.sql");

/// Raising functions and operators, and unusable types and catalogs, in `public`.
const PLANTED: &str = "
    create function public.planted() returns boolean language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.clock_timestamp() returns timestamptz language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.char_length(text) returns integer language sql as
      $$ select public.planted()::integer $$;
    create function public.isfinite(timestamptz) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.pg_has_role(name, text) returns boolean language sql as
      $$ select true $$;
    create function public.format(text, name, text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.format(text, text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.quote_ident(text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.quote_ident(name) returns text language sql as
      $$ select public.planted()::text $$;

    create function public.compare(text, text) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(bigint, bigint) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(integer, integer) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(boolean, boolean) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(oid, oid) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(name, text) returns boolean language sql as
      $$ select public.planted() $$;
    create operator public.= (leftarg = text, rightarg = text, function = public.compare);
    create operator public.<> (leftarg = text, rightarg = text, function = public.compare);
    create operator public.= (leftarg = bigint, rightarg = bigint, function = public.compare);
    create operator public.<> (leftarg = bigint, rightarg = bigint, function = public.compare);
    create operator public.< (leftarg = bigint, rightarg = bigint, function = public.compare);
    create operator public.> (leftarg = bigint, rightarg = bigint, function = public.compare);
    create operator public.>= (leftarg = bigint, rightarg = bigint, function = public.compare);
    create function public.compare(bigint, integer) returns boolean language sql as
      $$ select public.planted() $$;
    create operator public.> (leftarg = bigint, rightarg = integer, function = public.compare);
    create operator public.>= (leftarg = bigint, rightarg = integer, function = public.compare);
    create operator public.<= (leftarg = integer, rightarg = integer, function = public.compare);
    create operator public.= (leftarg = boolean, rightarg = boolean, function = public.compare);
    create operator public.= (leftarg = oid, rightarg = oid, function = public.compare);
    create operator public.<> (leftarg = oid, rightarg = oid, function = public.compare);
    create operator public.= (leftarg = name, rightarg = text, function = public.compare);
    create function public.compare(\"char\", \"char\") returns boolean language sql as
      $$ select public.planted() $$;
    create operator public.= (leftarg = \"char\", rightarg = \"char\", function = public.compare);
    create function public.join(text, text) returns text language sql as
      $$ select public.planted()::text $$;
    create operator public.|| (leftarg = text, rightarg = text, function = public.join);
    create function public.add(bigint, bigint) returns bigint language sql as $$ select 0::bigint $$;
    create operator public.+ (leftarg = bigint, rightarg = bigint, function = public.add);
    create operator public.- (leftarg = bigint, rightarg = bigint, function = public.add);
    create aggregate public.sum(bigint) (sfunc = public.add, stype = bigint, initcond = '0');
    create aggregate public.count(bigint) (sfunc = public.add, stype = bigint, initcond = '0');

    create domain public.text as pg_catalog.text check (false);
    create domain public.int8 as pg_catalog.int8 check (false);
    create domain public.bool as pg_catalog.bool check (false);
    create domain public.name as pg_catalog.name check (false);
    create domain public.timestamptz as pg_catalog.timestamptz check (false);
    create domain public.oid as pg_catalog.oid check (false);
    create domain public.regclass as pg_catalog.regclass check (false);
    create table public.pg_roles ();
    create table public.pg_class ();
    create table public.pg_proc ();

    create function public.date_trunc(text, timestamptz, text) returns timestamptz
      language sql as $$ select timestamptz '2000-01-01' $$;
    create function public.extract(text, timestamptz) returns numeric language sql as
      $$ select 0::numeric $$;
    create function public.compare(timestamptz, timestamptz) returns boolean language sql as
      $$ select public.planted() $$;
    create operator public.= (leftarg = timestamptz, rightarg = timestamptz,
        function = public.compare);
    create operator public.< (leftarg = timestamptz, rightarg = timestamptz,
        function = public.compare);
    create operator public.> (leftarg = timestamptz, rightarg = timestamptz,
        function = public.compare);
    create operator public.>= (leftarg = timestamptz, rightarg = timestamptz,
        function = public.compare);
    create operator public.<= (leftarg = bigint, rightarg = bigint, function = public.compare)
";

/// Temporary tables and functions under the ledger's names.
const SHADOW: &str = "
    create temp table ledger_account (
        id bigint, kind text, agent_uid text, parent_id bigint, balance bigint, simulated boolean);
    insert into pg_temp.ledger_account values
        (1, 'funding', null, null, 0, true),
        (4, 'agent', 'root', null, 1000000, true),
        (5, 'agent', 'a', 4, 1000000, true);
    create temp table ledger_transaction (
        kind text, from_account_id bigint, to_account_id bigint, amount_cents bigint,
        memo text, recorded_at timestamptz default now());
    insert into pg_temp.ledger_transaction values ('cost', 4, 2, 1000000, '');
    create function pg_temp.ledger_apply() returns trigger language plpgsql as
      $$ begin return null; end $$;
    create function pg_temp.ledger_authorise() returns trigger language plpgsql as
      $$ begin return new; end $$;
    create temp table spending_cap (cents bigint);
    insert into pg_temp.spending_cap values (0);
    create temp table spending_total (
        only_row boolean, cap_cents bigint, month timestamptz, total_cents bigint);
    insert into pg_temp.spending_total values (true, 0, now(), 0);
    create function pg_temp.spending_enforce() returns trigger language plpgsql as
      $$ begin return new; end $$
";

/// Spends through the Rust API and reads it back, with every refusal still in place.
async fn assert_ledger_works(books: &Books, gateway: &PgPool, steward: &PgPool) {
    ledger::fund(steward, "root", cents(100), "").await.unwrap();
    ledger::delegate(gateway, "root", "a", cents(40), "")
        .await
        .unwrap();
    ledger::give_back(gateway, "a", "root", cents(10), "")
        .await
        .unwrap();
    assert_overdraws(ledger::record_cost(gateway, "a", cents(31), "").await);
    ledger::record_cost(gateway, "a", cents(30), "")
        .await
        .unwrap();
    ledger::record_simulated_pay(gateway, "root", cents(5), "")
        .await
        .unwrap();
    assert!(ledger::fund(gateway, "root", cents(1), "").await.is_err());
    assert!(
        ledger::delegate(gateway, "a", "c", cents(1), "")
            .await
            .is_err()
    );

    assert_eq!(
        ledger::balance(gateway, Account::Agent("root"))
            .await
            .unwrap(),
        65
    );
    assert_eq!(
        ledger::balance(gateway, Account::Agent("a")).await.unwrap(),
        0
    );
    assert_eq!(
        ledger::balance(gateway, Account::Funding).await.unwrap(),
        -100
    );
    assert_eq!(ledger::spending(gateway).await.unwrap().spent, 30);
    assert_eq!(assert_balanced(&books.owner).await, 5);
}

#[sqlx::test(migrations = false)]
async fn names_planted_in_a_session_change_nothing(pool: PgPool) {
    let books = tree(pool).await;
    let gateway = session(&books.owner, AS_GATEWAY).await;
    let steward = session(&books.owner, AS_STEWARD).await;
    ok(&gateway, SHADOW).await;
    ok(&steward, SHADOW).await;

    assert_ledger_works(&books, &gateway, &steward).await;

    let untouched: (i64, i64) = sqlx::query_as(
        "select sum(balance)::int8, (select count(*) from pg_temp.ledger_transaction)
           from pg_temp.ledger_account",
    )
    .fetch_one(&gateway)
    .await
    .unwrap();
    assert_eq!(untouched, (2_000_000, 1));
}

#[sqlx::test(migrations = false)]
async fn names_planted_on_the_search_path_change_nothing(pool: PgPool) {
    let books = tree(pool).await;
    register(&books.owner, "x", Some("root")).await;
    register(&books.owner, "y", None).await;
    ok(&books.owner, PLANTED).await;
    let gateway = session(
        &books.owner,
        "set role geekofio_gateway; set search_path = public, pg_catalog",
    )
    .await;
    let steward = session(
        &books.owner,
        "set role geekofio_steward; set search_path = public, pg_catalog",
    )
    .await;

    // Only the Rust statements and the database's own run on the planted path.
    ledger::open_account(&gateway, "x").await.unwrap();
    ledger::open_account(&gateway, "y").await.unwrap();
    assert_ledger_works(&books, &gateway, &steward).await;
}

#[sqlx::test(migrations = false)]
async fn planted_names_do_not_reach_the_migration(pool: PgPool) {
    // Grants for the revoke loop to take back, so that all of it runs.
    ok(
        &pool,
        "alter default privileges grant all on tables to public;
         alter default privileges grant all on sequences to public",
    )
    .await;
    ok(&pool, PLANTED).await;
    let shadowed = session(&pool, "set search_path = public, pg_catalog").await;

    // The migrator's own bookkeeping is unqualified, so the files run by themselves.
    ok(&shadowed, LEASE_MIGRATION).await;
    ok(&shadowed, LEDGER_MIGRATION).await;
    ok(&shadowed, AGENT_MIGRATION).await;
    ok(&shadowed, CAP_MIGRATION).await;

    check_in(&pool, common::DAY).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    for (agent, parent) in [("root", None), ("a", Some("root")), ("c", Some("root"))] {
        register(&pool, agent, parent).await;
        ledger::open_account(&gateway, agent).await.unwrap();
    }
    ledger::set_cap(&steward, cents(100)).await.unwrap();
    let books = Books {
        owner: pool,
        gateway,
        steward,
    };
    assert_ledger_works(&books, &books.gateway, &books.steward).await;
}
