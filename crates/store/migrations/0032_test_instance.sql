-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- The mark of a test instance's store. Only the table's owner can set it, on a store that holds
-- nothing yet, and it is never changed or removed. No row means a store for real use.
-- A marked store records no end of a pilot, which is a record about something real.
create table geekofio.test_instance (
    singleton pg_catalog.bool not null default true
        constraint test_instance_once primary key
        constraint test_instance_single check (singleton),
    marked_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp()
);

-- The owner is checked here too, so that a mistaken grant on the table lets no other role mark.
create function geekofio.test_instance_on_a_new_store() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if not pg_catalog.pg_has_role(
        current_user,
        (select c.relowner from pg_catalog.pg_class c
          where c.oid operator(pg_catalog.=) tg_relid),
        'usage')
    then
        raise exception using
            errcode = 'insufficient_privilege',
            constraint = 'test_instance_by_the_owner',
            message = 'only the owner marks a test instance';
    end if;
    -- Under a stricter level the snapshot predates the locks, and a write committed since would
    -- not be seen.
    if pg_catalog.current_setting('transaction_isolation')
        operator(pg_catalog.<>) 'read committed'
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'test_instance_read_committed',
            message = 'the mark is set at read committed';
    end if;
    -- Held to the commit, so that no first write slips in beside the mark.
    lock table geekofio.audit_entry, geekofio.steward_stop, geekofio.steward_check_in,
        geekofio.agent, geekofio.spending_cap, geekofio.approval_request, geekofio.action,
        geekofio.kept_text, geekofio.agent_kind, geekofio.charter_in_force, geekofio.pilot_end
        in share mode;
    if exists (select from geekofio.audit_entry)
        or exists (select from geekofio.steward_stop)
        or exists (select from geekofio.steward_check_in)
        or exists (select from geekofio.agent)
        or exists (select from geekofio.spending_cap)
        or exists (select from geekofio.approval_request)
        or exists (select from geekofio.action)
        or exists (select from geekofio.kept_text)
        or exists (select from geekofio.agent_kind)
        or exists (select from geekofio.charter_in_force)
        or exists (select from geekofio.pilot_end)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'test_instance_on_a_new_store',
            message = 'a store that holds anything is not made a test instance';
    end if;
    return new;
end
$$;

create trigger test_instance_on_a_new_store before insert on geekofio.test_instance
    for each row execute function geekofio.test_instance_on_a_new_store();
create trigger test_instance_is_final before update or delete or truncate on geekofio.test_instance
    for each statement execute function geekofio.agent_is_final();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.test_instance enable always trigger test_instance_on_a_new_store;
alter table geekofio.test_instance enable always trigger test_instance_is_final;

-- The insert takes `row exclusive` on the table before this runs, which the mark's `share`
-- lock conflicts with. So an end waits for a mark being set and then sees it, and a mark waits
-- for an end being recorded and then sees that.
create function geekofio.pilot_end_not_on_a_test_instance() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if pg_catalog.current_setting('transaction_isolation')
        operator(pg_catalog.<>) 'read committed'
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'pilot_end_read_committed',
            message = 'the end of the pilot is recorded at read committed';
    end if;
    if exists (select from geekofio.test_instance) then
        raise exception using
            errcode = 'check_violation',
            constraint = 'pilot_end_not_on_a_test_instance',
            message = 'a test instance records no end of a pilot';
    end if;
    return new;
end
$$;

create trigger pilot_end_not_on_a_test_instance before insert on geekofio.pilot_end
    for each row execute function geekofio.pilot_end_not_on_a_test_instance();

-- `always` keeps it firing under `session_replication_role = replica`.
alter table geekofio.pilot_end enable always trigger pilot_end_not_on_a_test_instance;

-- A role that could execute a trigger function could attach it to a table of its own.
revoke all on function geekofio.test_instance_on_a_new_store() from public;
revoke all on function geekofio.pilot_end_not_on_a_test_instance() from public;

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
                         'geekofio.test_instance'::pg_catalog.regclass::pg_catalog.oid
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=) any (array[
                         'geekofio.test_instance_on_a_new_store()'::pg_catalog.regprocedure,
                         'geekofio.pilot_end_not_on_a_test_instance()'::pg_catalog.regprocedure
                     ]::pg_catalog.oid[])
          ) granted
         cross join lateral pg_catalog.aclexplode(granted.acl) a
          left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
         where a.grantee operator(pg_catalog.<>) granted.owner
    loop
        execute pg_catalog.format('revoke all on %s from %s', target, grantee);
    end loop;
end
$$;

-- The server reads the mark as the gateway. A role holder gets nothing on it.
grant select on geekofio.test_instance to geekofio_gateway, geekofio_steward;
