-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- A person's record that the pilot has ended, charter 3.4. It holds one row at most, and no
-- row means the pilot has not ended.
create table geekofio.pilot_end (
    singleton pg_catalog.bool not null default true
        constraint pilot_end_once primary key
        constraint pilot_end_single check (singleton),
    ended_at pg_catalog.timestamptz not null,
    ended_by pg_catalog.text not null,
    legal_entity_exists pg_catalog.bool not null
        constraint pilot_end_entity_exists check (legal_entity_exists),
    insured pg_catalog.bool not null
        constraint pilot_end_insured check (insured),
    may_lawfully_employ pg_catalog.bool not null
        constraint pilot_end_may_employ check (may_lawfully_employ),
    results_published pg_catalog.bool not null
        constraint pilot_end_results_published check (results_published)
);

-- The role is checked here too, so that a mistaken grant on the table lets no other role write.
create function geekofio.pilot_end_allowed() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if (current_user operator(pg_catalog.=) 'geekofio_steward') is not true then
        raise exception using
            errcode = 'insufficient_privilege',
            constraint = 'pilot_end_by_the_steward',
            message = 'only the steward records the end of the pilot';
    end if;
    new.ended_at := pg_catalog.clock_timestamp();
    new.ended_by := session_user;
    return new;
end
$$;

create trigger pilot_end_allowed before insert on geekofio.pilot_end
    for each row execute function geekofio.pilot_end_allowed();
create trigger pilot_end_is_final before update or delete or truncate on geekofio.pilot_end
    for each statement execute function geekofio.agent_is_final();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.pilot_end enable always trigger pilot_end_allowed;
alter table geekofio.pilot_end enable always trigger pilot_end_is_final;

-- The log holds one entry for the pilot's end. Only a person's act has an empty chain and is
-- allowed, so a request refused under the same name takes its place in neither.
create unique index audit_entry_one_pilot_end on geekofio.audit_entry (action)
    where action operator(pg_catalog.=) 'Geekofio::Action::"endPilot"'
      and outcome operator(pg_catalog.=) 'allow'
      and pg_catalog.cardinality(chain) operator(pg_catalog.=) 0;

revoke all on function geekofio.pilot_end_allowed() from public;

do $$
declare
    target pg_catalog.text;
    grantee pg_catalog.text;
begin
    for target, grantee in
        select granted.target,
               coalesce(pg_catalog.quote_ident(r.rolname::pg_catalog.text), 'public')
          from (
              select 'table ' operator(pg_catalog.||)
                         c.oid::pg_catalog.regclass::pg_catalog.text as target,
                     c.relacl as acl, c.relowner as owner
                from pg_catalog.pg_class c
               where c.oid operator(pg_catalog.=)
                         'geekofio.pilot_end'::pg_catalog.regclass::pg_catalog.oid
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=)
                         'geekofio.pilot_end_allowed()'::pg_catalog.regprocedure::pg_catalog.oid
          ) granted
         cross join lateral pg_catalog.aclexplode(granted.acl) a
          left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
         where a.grantee operator(pg_catalog.<>) granted.owner
    loop
        execute pg_catalog.format('revoke all on %s from %s', target, grantee);
    end loop;
end
$$;

-- The gateway reads whether the pilot has ended, and not who recorded it.
grant select (ended_at, legal_entity_exists, insured, may_lawfully_employ, results_published)
    on geekofio.pilot_end to geekofio_gateway;
grant select on geekofio.pilot_end to geekofio_steward, geekofio_auditor;
grant insert (legal_entity_exists, insured, may_lawfully_employ, results_published)
    on geekofio.pilot_end to geekofio_steward;
