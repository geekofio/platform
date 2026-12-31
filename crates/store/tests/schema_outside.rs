//! Ways around the protections from outside the release's schemas, what a deployment may do
//! there without being reported, and changes to things the release does not ship.

mod common;

#[macro_use]
#[path = "common/schema.rs"]
mod inventory;

use common::{migrate, session};
use geekofio_store::schema;
use inventory::{changes, owner, shipped};
use sqlx::PgPool;

case!(
    a_view_over_one_of_ours,
    "create view public.v as select * from geekofio.kept_text;
     grant select, delete on public.v to geekofio_gateway",
    ["outside view | public.v | unexpected"]
);
case!(
    a_materialized_copy_of_one_of_ours,
    "create materialized view public.m as select * from geekofio.kept_text",
    ["outside materialized view | public.m | unexpected"]
);
case!(
    a_rule_elsewhere_that_writes_to_one_of_ours,
    "create table public.t (x int);
     create rule r as on insert to public.t do also delete from geekofio.kept_text",
    ["outside rule | r on public.t | unexpected"]
);
// A body records nothing about the tables it names.
case!(
    a_function_elsewhere_that_runs_as_its_owner,
    "create function public.f() returns void language plpgsql security definer as
       $$ begin delete from geekofio.kept_text; end $$",
    ["outside function | public.f() | unexpected"]
);
case!(
    a_function_elsewhere_granted_to_one_of_the_three,
    "create function public.f() returns int language sql security definer as 'select 1';
     revoke all on function public.f() from public;
     grant execute on function public.f() to geekofio_auditor",
    ["outside function | public.f() | unexpected"]
);
case!(
    a_function_elsewhere_that_a_trigger_runs,
    "create function public.f() returns trigger language plpgsql security definer as
       $$ begin return new; end $$;
     revoke all on function public.f() from public;
     create table public.t (x int);
     create trigger t before insert on public.t for each row execute function public.f()",
    ["outside function | public.f() | unexpected"]
);
// Migration 0003 names this: the trigger moves balances with no movement recorded.
case!(
    one_of_our_trigger_functions_on_a_table_elsewhere,
    "create table public.t (like geekofio.ledger_transaction);
     create trigger t after insert on public.t
       for each row execute function geekofio.ledger_apply();
     grant insert on public.t to geekofio_gateway",
    ["outside trigger | t on public.t | unexpected"]
);
case!(
    one_of_our_invoker_trigger_functions_elsewhere,
    "create table public.t (x int);
     create trigger t before insert on public.t
       for each row execute function geekofio.audit_entry_is_final()",
    ["outside trigger | t on public.t | unexpected"]
);
// An aggregate runs its functions without asking whether the caller may execute them.
case!(
    a_function_elsewhere_that_an_aggregate_steps_with,
    "create function public.w(int, int) returns int language sql security definer
       as 'select 0';
     revoke all on function public.w(int, int) from public;
     create aggregate public.total(int) (sfunc = public.w, stype = int, initcond = '0')",
    ["outside function | public.w(integer, integer) | unexpected"]
);
case!(
    a_function_elsewhere_that_an_aggregate_ends_with,
    "create function public.w(int) returns int language sql security definer as 'select 0';
     revoke all on function public.w(int) from public;
     create function public.keep(int, int) returns int language sql as 'select $1';
     create aggregate public.total(int)
       (sfunc = public.keep, stype = int, initcond = '0', finalfunc = public.w)",
    ["outside function | public.w(integer) | unexpected"]
);
case!(
    a_function_elsewhere_that_an_aggregate_combines_with,
    "create function public.w(int, int) returns int language sql security definer
       as 'select 0';
     revoke all on function public.w(int, int) from public;
     create function public.keep(int, int) returns int language sql as 'select $1';
     create aggregate public.total(int)
       (sfunc = public.keep, stype = int, initcond = '0', combinefunc = public.w)",
    ["outside function | public.w(integer, integer) | unexpected"]
);
case!(
    a_function_elsewhere_that_a_moving_aggregate_steps_with,
    "create function public.w(int, int) returns int language sql security definer
       as 'select 0';
     revoke all on function public.w(int, int) from public;
     create function public.keep(int, int) returns int language sql as 'select $1';
     create aggregate public.total(int)
       (sfunc = public.keep, stype = int, initcond = '0', msfunc = public.w,
        minvfunc = public.keep, mstype = int, minitcond = '0')",
    ["outside function | public.w(integer, integer) | unexpected"]
);
case!(
    a_function_elsewhere_that_a_moving_aggregate_takes_back_with,
    "create function public.w(int, int) returns int language sql security definer
       as 'select 0';
     revoke all on function public.w(int, int) from public;
     create function public.keep(int, int) returns int language sql as 'select $1';
     create aggregate public.total(int)
       (sfunc = public.keep, stype = int, initcond = '0', msfunc = public.keep,
        minvfunc = public.w, mstype = int, minitcond = '0')",
    ["outside function | public.w(integer, integer) | unexpected"]
);
case!(
    a_function_elsewhere_that_a_moving_aggregate_ends_with,
    "create function public.w(int) returns int language sql security definer as 'select 0';
     revoke all on function public.w(int) from public;
     create function public.keep(int, int) returns int language sql as 'select $1';
     create aggregate public.total(int)
       (sfunc = public.keep, stype = int, initcond = '0', msfunc = public.keep,
        minvfunc = public.keep, mstype = int, minitcond = '0', mfinalfunc = public.w)",
    ["outside function | public.w(integer) | unexpected"]
);
case!(
    an_aggregate_over_one_of_our_definer_functions,
    "create function public.keep(text, text) returns text language sql as 'select $2';
     create aggregate public.r(text)
       (sfunc = public.keep, stype = text, finalfunc = geekofio.ledger_hold_return)",
    ["outside aggregate | public.r(text) | unexpected"]
);
// The release ships no invoker function an aggregate can call, so one is made so.
case!(
    an_aggregate_over_one_of_our_invoker_functions,
    "alter function geekofio.ledger_hold_return(text) security invoker;
     create function public.keep(text, text) returns text language sql as 'select $2';
     create aggregate public.r(text)
       (sfunc = public.keep, stype = text, finalfunc = geekofio.ledger_hold_return)",
    [
        "function | geekofio.ledger_hold_return(child text) | security definer -> invoker",
        "outside aggregate | public.r(text) | unexpected",
    ]
);
// Building an index over ranges runs this without asking who may.
case!(
    a_function_elsewhere_that_a_range_measures_with,
    "create function public.w(int, int) returns float8 language sql immutable security definer
       as 'select 0::float8';
     create type public.r as range (subtype = int, subtype_diff = public.w);
     revoke all on function public.w(int, int) from public",
    ["outside function | public.w(integer, integer) | unexpected"]
);
case!(
    a_schema_that_one_of_the_three_owns,
    "create schema x authorization geekofio_gateway",
    [
        "grant | CREATE on schema x to geekofio_gateway | unexpected",
        "outside schema | x owned by geekofio_gateway | unexpected",
    ]
);
case!(
    a_schema_that_one_of_the_three_owns_and_cannot_create_in,
    "create schema x authorization geekofio_steward;
     revoke create on schema x from geekofio_steward",
    ["outside schema | x owned by geekofio_steward | unexpected"]
);
case!(
    a_database_anyone_may_create_in,
    "grant create on database \"{database}\" to public",
    ["grant | CREATE on this database to PUBLIC | unexpected"]
);
case!(
    an_operator_that_takes_one_of_our_rows,
    "create function public.same(geekofio.agent, int) returns boolean language sql
       as 'select true';
     create operator public.= (leftarg = geekofio.agent, rightarg = int, function = public.same)",
    ["look-alike | operator public.=(geekofio.agent,integer) | unexpected"]
);
case!(
    a_cast_to_one_of_our_rows,
    "create function public.to_agent(int) returns geekofio.agent language sql
       as 'select null::geekofio.agent';
     create cast (int as geekofio.agent) with function public.to_agent(int)",
    ["look-alike | cast (integer AS geekofio.agent) | unexpected"]
);
case!(
    a_schema_grant_that_lets_the_gateway_create,
    "grant create on schema geekofio to geekofio_gateway",
    ["grant | CREATE on schema geekofio to geekofio_gateway | unexpected"]
);
case!(
    a_grant_on_the_schema_of_the_record,
    "grant usage on schema geekofio_migrations to geekofio_gateway",
    ["grant | USAGE on schema geekofio_migrations to geekofio_gateway | unexpected"]
);
case!(
    a_sequence_the_gateway_may_move,
    "grant update on sequence geekofio.agent_id_seq to geekofio_gateway",
    ["grant | UPDATE on sequence geekofio.agent_id_seq to geekofio_gateway | unexpected"]
);
case!(
    a_constraint_that_old_rows_escape,
    "alter table geekofio.audit_entry drop constraint audit_entry_hash_length;
     alter table geekofio.audit_entry add constraint audit_entry_hash_length
       check (pg_catalog.octet_length(hash) operator(pg_catalog.=) 32) not valid",
    [
        "constraint | audit_entry_hash_length on geekofio.audit_entry | definition CHECK \
         ((octet_length(hash) = 32)) -> CHECK ((octet_length(hash) = 32)) NOT VALID"
    ]
);
case!(
    a_policy_added,
    "create policy extra on geekofio.kept_text for select to geekofio_auditor using (true)",
    ["policy | extra on geekofio.kept_text | unexpected"]
);
case!(
    a_policy_dropped,
    "drop policy kept_text_gateway_reads on geekofio.kept_text",
    ["policy | kept_text_gateway_reads on geekofio.kept_text | missing"]
);
case!(
    default_privileges_for_everywhere,
    "alter default privileges grant select on tables to pg_monitor",
    [
        "default privilege | DELETE on new objects of type r made by (migrator) in every schema \
         to (migrator) | unexpected",
        "default privilege | INSERT on new objects of type r made by (migrator) in every schema \
         to (migrator) | unexpected",
        "default privilege | MAINTAIN on new objects of type r made by (migrator) in every \
         schema to (migrator) | unexpected",
        "default privilege | REFERENCES on new objects of type r made by (migrator) in every \
         schema to (migrator) | unexpected",
        "default privilege | SELECT on new objects of type r made by (migrator) in every schema \
         to (migrator) | unexpected",
        "default privilege | SELECT on new objects of type r made by (migrator) in every schema \
         to pg_monitor | unexpected",
        "default privilege | TRIGGER on new objects of type r made by (migrator) in every schema \
         to (migrator) | unexpected",
        "default privilege | TRUNCATE on new objects of type r made by (migrator) in every \
         schema to (migrator) | unexpected",
        "default privilege | UPDATE on new objects of type r made by (migrator) in every schema \
         to (migrator) | unexpected",
    ]
);
case!(
    default_privileges_in_our_schema_for_another_role,
    "alter default privileges in schema geekofio grant delete on tables to pg_monitor",
    [
        "default privilege | DELETE on new objects of type r made by (migrator) in geekofio to \
         pg_monitor | unexpected"
    ]
);
case!(
    default_privileges_elsewhere_for_one_of_the_three,
    "create schema elsewhere;
     alter default privileges in schema elsewhere grant delete on tables to geekofio_gateway",
    [
        "default privilege | DELETE on new objects of type r made by (migrator) in elsewhere to \
         geekofio_gateway | unexpected"
    ]
);
case!(
    default_privileges_elsewhere_for_everyone,
    "create schema elsewhere;
     alter default privileges in schema elsewhere grant select on tables to public",
    [
        "default privilege | SELECT on new objects of type r made by (migrator) in elsewhere to \
         PUBLIC | unexpected"
    ]
);

#[sqlx::test(migrations = false)]
async fn a_rule_switched_off_after_it_was_made(pool: PgPool) {
    let made = "create rule swallow as on insert to geekofio.audit_entry do instead nothing";
    let off = "alter table geekofio.audit_entry disable rule swallow";
    assert_eq!(
        changes(pool, made, off).await,
        ["rule | swallow on geekofio.audit_entry | state O -> D"]
    );
}

#[sqlx::test(migrations = false)]
async fn an_event_trigger_switched_off(pool: PgPool) {
    let made = "create function public.note() returns event_trigger language plpgsql as
                  $$ begin end $$;
                create event trigger note on ddl_command_end execute function public.note()";
    assert_eq!(
        changes(pool, made, "alter event trigger note disable").await,
        ["event trigger | note | state O -> D"]
    );
}

#[sqlx::test(migrations = false)]
async fn what_a_deployment_does_for_itself_is_left_alone(pool: PgPool) {
    migrate(&pool).await;
    owner(
        &pool,
        "alter database \"{database}\" set search_path = pg_catalog, public;
         alter database \"{database}\" set timezone = 'UTC';
         revoke connect, temporary on database \"{database}\" from public;
         grant connect, temporary on database \"{database}\"
           to geekofio_gateway, geekofio_steward, geekofio_auditor;
         grant create on database \"{database}\" to pg_monitor;
         create extension citext;
         create extension pg_trgm;
         create table public._sqlx_migrations (version bigint primary key);
         create schema elsewhere authorization pg_monitor;
         grant usage on schema elsewhere to geekofio_gateway;
         alter default privileges in schema elsewhere grant select on tables to pg_monitor;
         create table elsewhere.unrelated (x int);
         create view elsewhere.v as select * from elsewhere.unrelated;
         create function elsewhere.plain() returns int language sql as 'select 1';
         create function elsewhere.kept() returns int language sql security definer
           as 'select 1';
         revoke all on function elsewhere.kept() from public;
         alter table geekofio.pilot_end add column gone int;
         alter table geekofio.pilot_end drop column gone",
    )
    .await;
    // A temporary table answers only its own session.
    let other = session(&pool, "create temporary table audit_entry (x int)").await;
    other.acquire().await.unwrap();
    assert_eq!(schema::check(&pool, &shipped()).await.unwrap(), []);
}
