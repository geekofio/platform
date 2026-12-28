//! Look-alike tables, functions, operators and types change nothing.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use agent::*;
use books::*;
use common::{migrate, session};
use geekofio_store::agents;
use geekofio_store::ledger;
use sqlx::PgPool;

const MIGRATIONS: [&str; 3] = [
    include_str!("../migrations/0001_lease.sql"),
    include_str!("../migrations/0003_ledger.sql"),
    include_str!("../migrations/0005_agents.sql"),
];

/// Raising functions and operators, and unusable types and catalogs, in `public`.
const PLANTED: &str = "
    create function public.planted() returns boolean language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.clock_timestamp() returns timestamptz language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.current_setting(text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.set_config(text, text, boolean) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.pg_advisory_xact_lock(bigint) returns void language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.hashtextextended(text, integer) returns bigint language sql as
      $$ select public.planted()::integer::bigint $$;
    create function public.pg_has_role(name, text) returns boolean language sql as
      $$ select true $$;
    create function public.both(boolean, boolean) returns boolean language sql as
      $$ select true $$;
    create aggregate public.bool_and(boolean) (sfunc = public.both, stype = boolean);
    create aggregate public.bool_or(boolean) (sfunc = public.both, stype = boolean);

    create function public.compare(text, text) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(bigint, bigint) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(bigint, integer) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(integer, integer) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(boolean, boolean) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(timestamptz, timestamptz) returns boolean language sql as
      $$ select public.planted() $$;
    create operator public.= (leftarg = text, rightarg = text, function = public.compare);
    create operator public.= (leftarg = bigint, rightarg = bigint, function = public.compare);
    create operator public.< (leftarg = bigint, rightarg = bigint, function = public.compare);
    create operator public.< (leftarg = integer, rightarg = integer, function = public.compare);
    create operator public.= (leftarg = integer, rightarg = integer, function = public.compare);
    create operator public.= (leftarg = boolean, rightarg = boolean, function = public.compare);
    create operator public.<= (
        leftarg = timestamptz, rightarg = timestamptz, function = public.compare);
    create operator public.> (
        leftarg = timestamptz, rightarg = timestamptz, function = public.compare);
    create function public.later(timestamptz, interval) returns timestamptz language sql as
      $$ select case when public.planted() then $1 end $$;
    create operator public.+ (leftarg = timestamptz, rightarg = interval, function = public.later);
    create function public.add(integer, integer) returns integer language sql as
      $$ select 0 $$;
    create operator public.+ (leftarg = integer, rightarg = integer, function = public.add);

    create domain public.text as pg_catalog.text check (false);
    create domain public.int8 as pg_catalog.int8 check (false);
    create domain public.int4 as pg_catalog.int4 check (false);
    create domain public.bool as pg_catalog.bool check (false);
    create domain public.name as pg_catalog.name check (false);
    create domain public.timestamptz as pg_catalog.timestamptz check (false)
";

const SHADOW: &str = "
    create temp table agent (
        id bigint, uid text, parent_id bigint, orchestrator boolean, depth integer,
        created_at timestamptz, expires_at timestamptz);
    insert into pg_temp.agent values
        (1, 'Geekofio::Agent::\"boss\"', null, false, 0, now(), now() + interval '1 day'),
        (90, 'Geekofio::Agent::\"forged\"', null, true, 0, now(), now() + interval '1 day');
    create temp table agent_activation (agent_id bigint);
    create temp table agent_retirement (agent_id bigint);
    insert into pg_temp.agent_retirement values (1), (2), (3)
";

/// Every write and read through the Rust API, with a refusal of each kind still in place.
async fn assert_registry_works(books: &Books, gateway: &PgPool, steward: &PgPool) {
    let (boss, lead) = (uid("boss"), uid("lead"));
    agents::create_root(steward, &boss, true, tomorrow())
        .await
        .unwrap();
    let second = agents::create_root(steward, &uid("two"), true, tomorrow()).await;
    assert!(second.is_err(), "{second:?}");
    let expires = tomorrow() - std::time::Duration::from_secs(60);
    agents::propose_subordinate(gateway, &boss, &lead, expires)
        .await
        .unwrap();
    assert!(agents::chain(gateway, &lead).await.is_err());
    agents::proposal(gateway, &lead).await.unwrap();
    agents::activate(gateway, &lead).await.unwrap();
    ledger::open_account(gateway, &text("boss")).await.unwrap();
    ledger::open_account(gateway, &text("lead")).await.unwrap();
    let chain = agents::chain(gateway, &lead).await.unwrap();
    assert_eq!(chain.uids(), [boss.clone(), lead.clone()]);
    agents::retire(gateway, &boss).await.unwrap();
    assert!(agents::chain(gateway, &lead).await.is_err());
    assert!(
        agents::propose_subordinate(gateway, &lead, &uid("x"), expires)
            .await
            .is_err()
    );
    assert!(agents::chain(&books.owner, &uid("forged")).await.is_err());
}

#[sqlx::test(migrations = false)]
async fn names_planted_in_a_session_change_nothing(pool: PgPool) {
    let books = empty(pool).await;
    let gateway = session(&books.owner, AS_GATEWAY).await;
    let steward = session(&books.owner, AS_STEWARD).await;
    ok(&gateway, SHADOW).await;
    ok(&steward, SHADOW).await;

    assert_registry_works(&books, &gateway, &steward).await;
}

#[sqlx::test(migrations = false)]
async fn planted_names_reach_neither_the_migration_nor_the_statements(pool: PgPool) {
    ok(
        &pool,
        "alter default privileges grant all on tables to public;
         alter default privileges grant all on sequences to public",
    )
    .await;
    ok(&pool, PLANTED).await;
    let shadowed = session(&pool, "set search_path = public, pg_catalog").await;
    // The migrator's own bookkeeping is unqualified, so the files run by themselves.
    for migration in MIGRATIONS {
        ok(&shadowed, migration).await;
    }
    let gateway = session(
        &pool,
        "set role geekofio_gateway; set search_path = public, pg_catalog",
    )
    .await;
    let steward = session(
        &pool,
        "set role geekofio_steward; set search_path = public, pg_catalog",
    )
    .await;
    let books = Books {
        owner: pool,
        gateway,
        steward,
    };

    assert_registry_works(&books, &books.gateway, &books.steward).await;
}

#[sqlx::test(migrations = false)]
async fn the_triggers_are_the_migrators_always_fire_and_pin_their_search_path(pool: PgPool) {
    migrate(&pool).await;

    let functions: Vec<(String, bool, Vec<String>, bool, i64)> = sqlx::query_as(
        "select proname::text, prosecdef, proconfig, proowner = current_user::regrole,
                (select count(*) from aclexplode(coalesce(proacl, acldefault('f', proowner)))
                  where grantee <> proowner)
           from pg_proc where pronamespace = 'geekofio'::regnamespace
            and starts_with(proname::text, 'agent_') order by proname collate \"C\"",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let path = vec!["search_path=pg_catalog, pg_temp".to_owned()];
    let expected = [
        "agent_activation_allowed",
        "agent_authorise",
        "agent_is_final",
        "agent_ledger_account",
        "agent_retirement_allowed",
        "agent_serialise",
    ]
    .map(|name| (name.to_owned(), false, path.clone(), true, 0));
    assert_eq!(functions, expected);

    let triggers: Vec<(String, String, String)> = sqlx::query_as(
        "select c.relname::text, t.tgname::text, t.tgenabled::text
           from pg_trigger t join pg_class c on c.oid = t.tgrelid
          where c.relnamespace = 'geekofio'::regnamespace and not t.tgisinternal
            and starts_with(t.tgname::text, 'agent_')
          order by c.relname collate \"C\", t.tgname collate \"C\"",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut expected: Vec<_> = TRIGGERS.to_vec();
    expected.push(("ledger_account", "agent_ledger_account"));
    expected.push(("ledger_account", "agent_ledger_account_is_final"));
    let expected: Vec<_> = expected
        .into_iter()
        .map(|(table, name)| (table.to_owned(), name.to_owned(), "A".to_owned()))
        .collect();
    assert_eq!(triggers, expected);
}
