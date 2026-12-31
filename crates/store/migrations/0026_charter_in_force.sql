-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- A person's record of which release of the charter is in force. The row with the latest id is
-- the one in force, and no row means none has been recorded.
create table geekofio.charter_in_force (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    recorded_at pg_catalog.timestamptz not null,
    recorded_by pg_catalog.text not null,
    charter_version pg_catalog.text not null
        constraint charter_in_force_version check (
            charter_version operator(pg_catalog.~)
                '^v(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})$'),
    charter_commit pg_catalog.bytea not null
        constraint charter_in_force_commit
            check (pg_catalog.octet_length(charter_commit) operator(pg_catalog.=) 20),
    policies_sha256 pg_catalog.bytea not null
        constraint charter_in_force_policies
            check (pg_catalog.octet_length(policies_sha256) operator(pg_catalog.=) 32)
);

-- Writers of the record take turns on the one row here. With no grant on the table no other
-- role can hold the lock, as any role could an advisory one.
create table geekofio.charter_in_force_gate (
    singleton pg_catalog.bool not null default true
        constraint charter_in_force_gate_once primary key
        constraint charter_in_force_gate_single check (singleton)
);
insert into geekofio.charter_in_force_gate default values;

-- The turn is held to the commit, so that ids follow the order of the commits. It is taken
-- before the id is drawn. It runs as the owner, which alone can lock the row.
create function geekofio.charter_in_force_turn() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    perform from geekofio.charter_in_force_gate for update;
    if not found then
        raise exception using
            errcode = 'object_not_in_prerequisite_state',
            constraint = 'charter_in_force_gate_missing',
            message = 'the row that orders writers of the charter record is missing';
    end if;
    return null;
end
$$;

-- The role is checked here too, so that a mistaken grant on the table lets no other role write.
create function geekofio.charter_in_force_allowed() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if (current_user operator(pg_catalog.=) 'geekofio_steward') is not true then
        raise exception using
            errcode = 'insufficient_privilege',
            constraint = 'charter_in_force_by_the_steward',
            message = 'only the steward records which charter is in force';
    end if;
    new.recorded_at := pg_catalog.clock_timestamp();
    new.recorded_by := session_user;
    return new;
end
$$;

create trigger charter_in_force_turn before insert on geekofio.charter_in_force
    for each statement execute function geekofio.charter_in_force_turn();
create trigger charter_in_force_allowed before insert on geekofio.charter_in_force
    for each row execute function geekofio.charter_in_force_allowed();
create trigger charter_in_force_is_final
    before update or delete or truncate on geekofio.charter_in_force
    for each statement execute function geekofio.agent_is_final();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.charter_in_force enable always trigger charter_in_force_turn;
alter table geekofio.charter_in_force enable always trigger charter_in_force_allowed;
alter table geekofio.charter_in_force enable always trigger charter_in_force_is_final;

-- The log holds one entry for each row. Only a person's act has an empty chain and is allowed,
-- so a request refused under the same name takes its place in neither.
create unique index audit_entry_one_charter_adoption on geekofio.audit_entry (resource)
    where action operator(pg_catalog.=) 'Geekofio::Action::"adoptCharterVersion"'
      and outcome operator(pg_catalog.=) 'allow'
      and pg_catalog.cardinality(chain) operator(pg_catalog.=) 0;

revoke all on function geekofio.charter_in_force_turn() from public;
revoke all on function geekofio.charter_in_force_allowed() from public;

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
                         'geekofio.charter_in_force'::pg_catalog.regclass::pg_catalog.oid
              union all
              select 'table ' operator(pg_catalog.||)
                         c.oid::pg_catalog.regclass::pg_catalog.text,
                     c.relacl, c.relowner
                from pg_catalog.pg_class c
               where c.oid operator(pg_catalog.=)
                         'geekofio.charter_in_force_gate'::pg_catalog.regclass::pg_catalog.oid
              union all
              select 'sequence ' operator(pg_catalog.||)
                         c.oid::pg_catalog.regclass::pg_catalog.text,
                     c.relacl, c.relowner
                from pg_catalog.pg_class c
               where c.oid operator(pg_catalog.=)
                         'geekofio.charter_in_force_id_seq'::pg_catalog.regclass::pg_catalog.oid
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=)
                         'geekofio.charter_in_force_turn()'
                             ::pg_catalog.regprocedure::pg_catalog.oid
                  or p.oid operator(pg_catalog.=)
                         'geekofio.charter_in_force_allowed()'
                             ::pg_catalog.regprocedure::pg_catalog.oid
          ) granted
         cross join lateral pg_catalog.aclexplode(granted.acl) a
          left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
         where a.grantee operator(pg_catalog.<>) granted.owner
    loop
        execute pg_catalog.format('revoke all on %s from %s', target, grantee);
    end loop;
end
$$;

-- The gateway reads what is in force and when it was recorded, and not who recorded it.
grant select (id, recorded_at, charter_version, charter_commit, policies_sha256)
    on geekofio.charter_in_force to geekofio_gateway;
grant select on geekofio.charter_in_force to geekofio_steward, geekofio_auditor;
grant insert (charter_version, charter_commit, policies_sha256)
    on geekofio.charter_in_force to geekofio_steward;
