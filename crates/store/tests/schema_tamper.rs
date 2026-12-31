//! Each way the database's owner can weaken one protection, and what the auditor's check then
//! finds. Every case starts from a database with nothing to report, and names all it expects.

mod common;

#[path = "common/schema.rs"]
mod inventory;

use common::{migrate, session};
use geekofio_store::schema;
use inventory::{lines, shipped};
use sqlx::{AssertSqlSafe, PgPool};

async fn finds(pool: PgPool, tamper: &str, expected: &[&str]) {
    migrate(&pool).await;
    let auditor = session(&pool, "set role geekofio_auditor").await;
    assert_eq!(schema::check(&auditor, &shipped()).await.unwrap(), []);
    let database = pool.connect_options().get_database().unwrap().to_owned();
    let tamper = tamper.replace("{database}", &database);
    sqlx::raw_sql(AssertSqlSafe(tamper))
        .execute(&pool)
        .await
        .unwrap();
    let found = schema::check(&auditor, &shipped()).await.unwrap();
    assert_eq!(lines(&found), expected);
}

macro_rules! case {
    ($name:ident, $tamper:expr, [$($expected:expr),+ $(,)?]) => {
        #[sqlx::test(migrations = false)]
        async fn $name(pool: PgPool) {
            finds(pool, $tamper, &[$($expected),+]).await;
        }
    };
}

case!(
    a_trigger_disabled,
    "alter table geekofio.audit_entry disable trigger audit_entry_is_final",
    ["trigger | audit_entry_is_final on geekofio.audit_entry | state always -> disabled"]
);
case!(
    a_trigger_that_a_replica_alone_runs,
    "alter table geekofio.audit_entry enable replica trigger audit_entry_is_final",
    ["trigger | audit_entry_is_final on geekofio.audit_entry | state always -> replica"]
);
case!(
    a_trigger_that_a_replica_session_skips,
    "alter table geekofio.audit_entry enable trigger audit_entry_is_final",
    ["trigger | audit_entry_is_final on geekofio.audit_entry | state always -> origin"]
);
case!(
    a_trigger_dropped,
    "drop trigger audit_entry_is_final on geekofio.audit_entry",
    ["trigger | audit_entry_is_final on geekofio.audit_entry | missing"]
);
case!(
    a_trigger_narrowed_by_a_condition,
    "drop trigger audit_entry_follows on geekofio.audit_entry;
     create trigger audit_entry_follows before insert on geekofio.audit_entry
       for each row when (false) execute function geekofio.audit_entry_follows();
     alter table geekofio.audit_entry enable always trigger audit_entry_follows",
    [
        "trigger | audit_entry_follows on geekofio.audit_entry | definition CREATE TRIGGER \
         audit_entry_follows BEFORE INSERT ON geekofio.audit_entry FOR EACH ROW EXECUTE FUNCTION \
         geekofio.audit_entry_follows() -> CREATE TRIGGER audit_entry_follows BEFORE INSERT ON \
         geekofio.audit_entry FOR EACH ROW WHEN (false) EXECUTE FUNCTION \
         geekofio.audit_entry_follows()"
    ]
);
case!(
    a_trigger_function_that_returns_early,
    "create or replace function geekofio.audit_entry_is_final() returns trigger
       language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
       as $$ begin return null; end $$",
    ["function | geekofio.audit_entry_is_final() | source changed"]
);
case!(
    a_function_without_its_search_path,
    "alter function geekofio.audit_entry_is_final() reset search_path",
    [
        "function | geekofio.audit_entry_is_final() | settings search_path=pg_catalog, pg_temp \
         -> none"
    ]
);
case!(
    a_function_made_security_definer,
    "alter function geekofio.audit_entry_is_final() security definer",
    ["function | geekofio.audit_entry_is_final() | security invoker -> definer"]
);
case!(
    a_function_made_security_invoker,
    "alter function geekofio.ledger_apply() security invoker",
    ["function | geekofio.ledger_apply() | security definer -> invoker"]
);
case!(
    a_function_made_stable,
    "alter function geekofio.audit_entry_is_final() stable",
    [
        "function | geekofio.audit_entry_is_final() | signature kind f () returns trigger \
         language plpgsql volatility v parallel u -> kind f () returns trigger language plpgsql \
         volatility s parallel u"
    ]
);
case!(
    a_trigger_function_open_to_everyone,
    "grant execute on function geekofio.audit_entry_is_final() to public",
    ["grant | EXECUTE on function geekofio.audit_entry_is_final() to PUBLIC | unexpected"]
);
case!(
    update_of_the_log_granted,
    "grant update on geekofio.audit_entry to geekofio_gateway",
    ["grant | UPDATE on table geekofio.audit_entry to geekofio_gateway | unexpected"]
);
case!(
    delete_from_the_log_granted,
    "grant delete on geekofio.audit_entry to geekofio_gateway",
    ["grant | DELETE on table geekofio.audit_entry to geekofio_gateway | unexpected"]
);
case!(
    truncate_of_the_log_granted,
    "grant truncate on geekofio.audit_entry to geekofio_gateway",
    ["grant | TRUNCATE on table geekofio.audit_entry to geekofio_gateway | unexpected"]
);
case!(
    a_grant_to_a_role_that_is_not_ours,
    "grant delete on geekofio.audit_entry to pg_monitor",
    ["grant | DELETE on table geekofio.audit_entry to pg_monitor | unexpected"]
);
case!(
    a_grant_that_can_be_passed_on,
    "grant insert on geekofio.audit_entry to geekofio_gateway with grant option",
    [
        "grant | INSERT on table geekofio.audit_entry to geekofio_gateway | granted yes -> with \
         grant option"
    ]
);
case!(
    a_column_grant_widened_to_the_table,
    "grant insert on geekofio.steward_check_in to geekofio_steward",
    ["grant | INSERT on table geekofio.steward_check_in to geekofio_steward | unexpected"]
);
case!(
    the_recorder_shown_to_the_gateway,
    "grant select (ended_by) on geekofio.pilot_end to geekofio_gateway",
    ["grant | SELECT on column geekofio.pilot_end.ended_by to geekofio_gateway | unexpected"]
);
case!(
    a_grant_taken_away,
    "revoke select on geekofio.audit_entry from geekofio_auditor",
    ["grant | SELECT on table geekofio.audit_entry to geekofio_auditor | missing"]
);
case!(
    the_record_of_migrations_opened,
    "grant delete on geekofio_migrations._sqlx_migrations to geekofio_steward",
    [
        "grant | DELETE on table geekofio_migrations._sqlx_migrations to geekofio_steward | \
         unexpected"
    ]
);
case!(
    a_constraint_dropped,
    "alter table geekofio.audit_entry drop constraint audit_entry_hash_length",
    ["constraint | audit_entry_hash_length on geekofio.audit_entry | missing"]
);
case!(
    a_constraint_hollowed_out,
    "alter table geekofio.audit_entry drop constraint audit_entry_hash_length,
       add constraint audit_entry_hash_length check (true)",
    [
        "constraint | audit_entry_hash_length on geekofio.audit_entry | definition CHECK \
         ((octet_length(hash) = 32)) -> CHECK (true)"
    ]
);
case!(
    a_unique_index_dropped,
    "drop index geekofio.audit_entry_one_pilot_end",
    ["index | geekofio.audit_entry_one_pilot_end | missing"]
);
case!(
    an_index_left_invalid,
    "update pg_catalog.pg_index set indisvalid = false
      where indexrelid = 'geekofio.ledger_transaction_action_once'::regclass",
    [
        "index | geekofio.ledger_transaction_action_once | state valid, ready, live, immediate \
         -> invalid, ready, live, immediate"
    ]
);
case!(
    a_foreign_key_that_checks_nothing,
    "alter table geekofio.agent_retirement disable trigger all;
     alter table geekofio.agent_retirement
       enable always trigger agent_retirement_allowed,
       enable always trigger agent_serialise,
       enable always trigger agent_is_final",
    [
        "constraint trigger | agent_retirement_of_an_agent running RI_FKey_check_ins on \
         geekofio.agent_retirement | state origin -> disabled",
        "constraint trigger | agent_retirement_of_an_agent running RI_FKey_check_upd on \
         geekofio.agent_retirement | state origin -> disabled",
    ]
);
case!(
    a_column_that_may_be_null,
    "alter table geekofio.audit_entry alter column hash drop not null",
    [
        "column | geekofio.audit_entry.hash | definition bytea not null -> bytea",
        "constraint | audit_entry_hash_not_null on geekofio.audit_entry | missing",
    ]
);
case!(
    a_column_with_another_default,
    "alter table geekofio.agent alter column orchestrator set default true",
    [
        "column | geekofio.agent.orchestrator | definition boolean not null default false -> \
         boolean not null default true"
    ]
);
case!(
    samples_of_a_key_taken_again,
    "alter table geekofio.kept_text alter column key set statistics -1",
    [
        "column | geekofio.kept_text.key | definition bytea not null default \
         (uuid_send(gen_random_uuid()) || uuid_send(gen_random_uuid())) statistics 0 -> bytea \
         not null default (uuid_send(gen_random_uuid()) || uuid_send(gen_random_uuid()))"
    ]
);
case!(
    ids_handed_out_of_order,
    "alter sequence geekofio.agent_id_seq cache 20",
    [
        "sequence | geekofio.agent_id_seq | parameters bigint start 1 increment 1 from 1 to \
         9223372036854775807 cache 1 no cycle -> bigint start 1 increment 1 from 1 to \
         9223372036854775807 cache 20 no cycle"
    ]
);
case!(
    a_table_that_a_crash_empties,
    "alter table geekofio.pilot_end set unlogged",
    ["table | geekofio.pilot_end | persistence logged -> unlogged"]
);
case!(
    row_security_off,
    "alter table geekofio.kept_text disable row level security",
    ["table | geekofio.kept_text | row security enabled -> off"]
);
case!(
    row_security_forced,
    "alter table geekofio.kept_text force row level security",
    ["table | geekofio.kept_text | row security enabled -> enabled, forced on the owner"]
);
case!(
    a_policy_loosened,
    "alter policy kept_text_gateway_reads on geekofio.kept_text using (true)",
    [
        "policy | kept_text_gateway_reads on geekofio.kept_text | definition permissive for r \
         to geekofio_gateway using (NOT by_steward) -> permissive for r to geekofio_gateway \
         using true"
    ]
);
case!(
    a_rule_added_to_the_log,
    "create rule swallow as on insert to geekofio.audit_entry do instead nothing",
    ["rule | swallow on geekofio.audit_entry | unexpected"]
);
case!(
    a_table_given_another_owner,
    "alter table geekofio.audit_entry owner to pg_monitor",
    ["table | geekofio.audit_entry | owner (migrator) -> pg_monitor"]
);
case!(
    a_function_given_another_owner,
    "alter function geekofio.audit_entry_is_final() owner to pg_monitor",
    ["function | geekofio.audit_entry_is_final() | owner (migrator) -> pg_monitor"]
);
case!(
    the_schema_given_another_owner,
    "alter schema geekofio owner to pg_monitor",
    ["schema | geekofio | owner (migrator) -> pg_monitor"]
);
case!(
    an_unknown_table,
    "create table geekofio.extra (id int)",
    [
        "column | geekofio.extra.id | unexpected",
        "table | geekofio.extra | unexpected",
    ]
);
case!(
    an_unknown_view,
    "create view geekofio.extra as select 1 as one",
    [
        "column | geekofio.extra.one | unexpected",
        "rule | \"_RETURN\" on geekofio.extra | unexpected",
        "view | geekofio.extra | unexpected",
    ]
);
case!(
    an_unknown_function,
    "create function geekofio.extra() returns int language sql as 'select 1';
     revoke all on function geekofio.extra() from public",
    ["function | geekofio.extra() | unexpected"]
);
// A new function has no stored grants, and PUBLIC may execute it all the same.
case!(
    an_unknown_function_left_open,
    "create function geekofio.extra() returns int language sql as 'select 1'",
    [
        "function | geekofio.extra() | unexpected",
        "grant | EXECUTE on function geekofio.extra() to PUBLIC | unexpected",
    ]
);
case!(
    an_unknown_type,
    "create type geekofio.extra as enum ('a')",
    ["object | type geekofio.extra | unexpected"]
);
case!(
    a_child_that_answers_for_its_parent,
    "create table public.extra () inherits (geekofio.pilot_end)",
    ["inheritance | public.extra from geekofio.pilot_end | unexpected",]
);
case!(
    a_look_alike_function,
    "create function public.audit_entry_follows() returns int language sql as 'select 1'",
    ["look-alike | function public.audit_entry_follows() | unexpected"]
);
case!(
    a_look_alike_table_in_a_new_schema,
    "create schema elsewhere; create table elsewhere.audit_entry (x int)",
    ["look-alike | relation elsewhere.audit_entry | unexpected"]
);
case!(
    a_look_alike_type,
    "create domain public.agent as text",
    ["look-alike | type public.agent | unexpected"]
);
case!(
    a_look_alike_operator,
    "create function public.same(text, text) returns boolean language sql as 'select true';
     create operator public.= (leftarg = text, rightarg = text, function = public.same)",
    ["look-alike | operator public.=(pg_catalog.text,pg_catalog.text) | unexpected"]
);
case!(
    a_cast,
    "create function public.as_bool(pg_catalog.text) returns boolean language sql as 'select true';
     create cast (pg_catalog.text as boolean) with function public.as_bool(pg_catalog.text)
       as implicit",
    ["look-alike | cast (pg_catalog.text AS boolean) | unexpected"]
);
case!(
    a_function_put_among_the_built_in_ones,
    "create function pg_catalog.extra() returns int language sql as 'select 1'",
    ["look-alike | function pg_catalog.extra() | unexpected"]
);
case!(
    a_schema_anyone_may_create_in,
    "grant create on schema public to public",
    ["grant | CREATE on schema public to PUBLIC | unexpected"]
);
case!(
    a_schema_the_gateway_may_create_in,
    "grant create on schema public to geekofio_gateway",
    ["grant | CREATE on schema public to geekofio_gateway | unexpected"]
);
case!(
    a_database_the_gateway_may_create_in,
    "grant create on database \"{database}\" to geekofio_gateway",
    ["grant | CREATE on this database to geekofio_gateway | unexpected"]
);
case!(
    a_database_the_gateway_owns,
    "alter database \"{database}\" owner to geekofio_gateway",
    ["database | this database | unexpected"]
);
case!(
    an_event_trigger,
    "create function public.note() returns event_trigger language plpgsql as
       $$ begin end $$;
     create event trigger note on ddl_command_end execute function public.note()",
    ["event trigger | note | unexpected"]
);
case!(
    default_privileges_that_open_new_tables,
    "alter default privileges in schema geekofio grant delete on tables to geekofio_gateway",
    [
        "default privilege | DELETE on new objects of type r made by (migrator) in geekofio to \
         geekofio_gateway | unexpected"
    ]
);
case!(
    a_database_that_skips_foreign_keys,
    "alter database \"{database}\" set session_replication_role = replica",
    ["setting | session_replication_role for every role in this database | unexpected"]
);
case!(
    a_path_that_names_the_catalogs_late,
    "alter database \"{database}\" set search_path = public, pg_catalog",
    ["setting | search_path for every role in this database | unexpected"]
);

case!(
    a_table_that_is_never_vacuumed,
    "alter table geekofio.pilot_end set (autovacuum_enabled = false)",
    ["table | geekofio.pilot_end | options none -> autovacuum_enabled=false"]
);
case!(
    ids_that_can_be_chosen,
    "alter table geekofio.agent alter column id set generated by default",
    [
        "column | geekofio.agent.id | definition bigint not null identity always -> bigint not \
         null identity by default"
    ]
);
case!(
    a_column_that_compares_another_way,
    "alter table geekofio.agent alter column uid type text collate \"C\"",
    ["column | geekofio.agent.uid | definition text not null -> text collate \"C\" not null"]
);
case!(
    a_foreign_key_put_off_to_the_commit,
    "alter table geekofio.agent_retirement
       alter constraint agent_retirement_of_an_agent deferrable initially deferred",
    [
        "constraint | agent_retirement_of_an_agent on geekofio.agent_retirement | definition \
         FOREIGN KEY (agent_id) REFERENCES geekofio.agent(id) -> FOREIGN KEY (agent_id) \
         REFERENCES geekofio.agent(id) DEFERRABLE INITIALLY DEFERRED",
        "constraint trigger | agent_retirement_of_an_agent running RI_FKey_check_ins on \
         geekofio.agent_retirement | definition events 5 -> events 5 deferrable initially \
         deferred",
        "constraint trigger | agent_retirement_of_an_agent running RI_FKey_check_upd on \
         geekofio.agent_retirement | definition events 17 -> events 17 deferrable initially \
         deferred",
        "constraint trigger | agent_retirement_of_an_agent running RI_FKey_noaction_del on \
         geekofio.agent | definition events 9 -> events 9 deferrable initially deferred",
        "constraint trigger | agent_retirement_of_an_agent running RI_FKey_noaction_upd on \
         geekofio.agent | definition events 17 -> events 17 deferrable initially deferred",
    ]
);
case!(
    a_rule_switched_off,
    "create rule swallow as on insert to geekofio.audit_entry do instead nothing;
     alter table geekofio.audit_entry disable rule swallow",
    ["rule | swallow on geekofio.audit_entry | unexpected"]
);
case!(
    a_function_that_skips_a_null,
    "alter function geekofio.ledger_hold_return(text) strict leakproof",
    [
        "function | geekofio.ledger_hold_return(child text) | signature kind f (child text) \
         returns bigint language plpgsql volatility v parallel u -> kind f (child text) returns \
         bigint language plpgsql volatility v parallel u strict leakproof"
    ]
);

/// What a deployment may set for itself is not reported.
#[sqlx::test(migrations = false)]
async fn a_deployments_own_settings_and_logins_are_left_alone(pool: PgPool) {
    migrate(&pool).await;
    let database = pool.connect_options().get_database().unwrap().to_owned();
    let settings = format!(
        "alter database \"{database}\" set search_path = pg_catalog, public;
         alter database \"{database}\" set timezone = 'UTC';
         revoke connect, temporary on database \"{database}\" from public;
         grant create on database \"{database}\" to pg_monitor;
         create schema elsewhere;
         grant create on schema elsewhere to pg_monitor;
         grant usage on schema elsewhere to geekofio_gateway;
         create table elsewhere.unrelated (x int);
         alter table geekofio.pilot_end add column gone int;
         alter table geekofio.pilot_end drop column gone"
    );
    sqlx::raw_sql(AssertSqlSafe(settings))
        .execute(&pool)
        .await
        .unwrap();
    // A temporary table answers only its own session.
    let other = session(&pool, "create temporary table audit_entry (x int)").await;
    other.acquire().await.unwrap();
    assert_eq!(schema::check(&pool, &shipped()).await.unwrap(), []);
}
