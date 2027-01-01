-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- A person who holds a role stops the system, and does nothing else, charter 3.6.
-- Roles are cluster-wide, so another database's migration can create it at the same moment.
do $$
begin
    if not exists (
        select from pg_catalog.pg_roles
         where rolname operator(pg_catalog.=) 'geekofio_role_holder')
    then
        create role geekofio_role_holder nologin;
    end if;
exception
    when duplicate_object or unique_violation then null;
end
$$;

-- An existing role is adopted. Refuse dangerous attributes or any membership.
do $$
declare
    role pg_catalog.record;
begin
    for role in
        select * from pg_catalog.pg_roles
         where rolname operator(pg_catalog.=) 'geekofio_role_holder'
    loop
        if role.rolsuper or role.rolcreaterole or role.rolcreatedb or role.rolreplication
            or role.rolbypassrls or role.rolcanlogin
        then
            raise exception 'role % has attributes it must not have', role.rolname;
        end if;
        if exists (
            select from pg_catalog.pg_roles other
             where other.oid operator(pg_catalog.<>) role.oid
               and pg_catalog.pg_has_role(role.oid, other.oid, 'member'))
        then
            raise exception 'role % is a member of another role', role.rolname;
        end if;
    end loop;
end
$$;

-- Null only for a stop from before the column existed.
alter table geekofio.steward_stop
    add column by_role pg_catalog.text,
    add constraint steward_stop_by_role_known check (
        by_role operator(pg_catalog.=) any (array[
            'geekofio_steward', 'geekofio_role_holder', 'other']::pg_catalog.text[]));

-- The role the writer acts as, never a login's name. It must stay security invoker, or
-- `current_user` would be the function's owner. A superuser holds every role and acts as
-- neither. A writer with neither role is not refused.
create function geekofio.steward_stop_by_role() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    new.by_role := case
        when (select r.rolsuper from pg_catalog.pg_roles r
               where r.rolname operator(pg_catalog.=) current_user)
            then 'other'
        when pg_catalog.pg_has_role(current_user, 'geekofio_steward'::pg_catalog.name, 'usage')
            then 'geekofio_steward'
        when pg_catalog.pg_has_role(
                 current_user, 'geekofio_role_holder'::pg_catalog.name, 'usage')
            then 'geekofio_role_holder'
        else 'other'
    end;
    return new;
end
$$;

create trigger steward_stop_by_role before insert on geekofio.steward_stop
    for each row execute function geekofio.steward_stop_by_role();

-- `always` keeps it firing under `session_replication_role = replica`.
alter table geekofio.steward_stop enable always trigger steward_stop_by_role;

-- `by_steward` marks a person's words, which the gateway does not read.
alter table geekofio.kept_text
    alter column by_steward set default
        pg_catalog.pg_has_role(current_user, 'geekofio_steward'::pg_catalog.name, 'usage')
        or pg_catalog.pg_has_role(
            current_user, 'geekofio_role_holder'::pg_catalog.name, 'usage');

-- The transaction that wrote the text. Set apart from the add, so that no old row gets one.
alter table geekofio.kept_text add column written_in pg_catalog.xid8;
alter table geekofio.kept_text
    alter column written_in set default pg_catalog.pg_current_xact_id();

-- A role holder sees a text only in the transaction that writes it, to fingerprint it and name
-- it in the stop. The time rules out an equal transaction id from before a dump and restore.
create policy kept_text_role_holder_reads on geekofio.kept_text
    for select to geekofio_role_holder using (
        written_in operator(pg_catalog.=) pg_catalog.pg_current_xact_id_if_assigned()
        and written_at operator(pg_catalog.>=) pg_catalog.transaction_timestamp());
create policy kept_text_role_holder_writes on geekofio.kept_text
    for insert to geekofio_role_holder with check (true);

-- The log takes every stop at its next append, under its lock, so one statement makes one.
create function geekofio.steward_stop_one_a_statement() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if (select pg_catalog.count(*) from made) operator(pg_catalog.>) 1 then
        raise exception using
            errcode = 'check_violation',
            constraint = 'steward_stop_one_a_statement',
            message = 'one statement makes at most one stop';
    end if;
    return null;
end
$$;

create trigger steward_stop_one_a_statement after insert on geekofio.steward_stop
    referencing new table as made
    for each statement execute function geekofio.steward_stop_one_a_statement();

alter table geekofio.steward_stop enable always trigger steward_stop_one_a_statement;

-- Whether a role holder wrote the text, as its stop's `by_role` would say.
alter table geekofio.kept_text add column by_holder pg_catalog.bool not null default false;
alter table geekofio.kept_text
    alter column by_holder set default
        pg_catalog.pg_has_role(
            current_user, 'geekofio_role_holder'::pg_catalog.name, 'usage')
        and not pg_catalog.pg_has_role(
            current_user, 'geekofio_steward'::pg_catalog.name, 'usage');

-- A role holder keeps a text only as a stop's note. Looked at when the transaction commits,
-- since the text is written ahead of the stop that names it.
create function geekofio.kept_text_named_by_stop() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if not exists (
        select from geekofio.steward_stop s where s.text_id operator(pg_catalog.=) new.id)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'kept_text_named_by_stop',
            message = 'a role holder''s text is kept only with the stop that names it';
    end if;
    return null;
end
$$;

create constraint trigger kept_text_named_by_stop after insert on geekofio.kept_text
    deferrable initially deferred
    for each row when (new.by_holder)
    execute function geekofio.kept_text_named_by_stop();

alter table geekofio.kept_text enable always trigger kept_text_named_by_stop;

-- Stops lock this until they commit. No application role has a grant on it, and the others only
-- try it and let go, so a stop waits here no longer than that takes. Nothing is stored in it.
create table geekofio.steward_stopping ();

-- Whether no stop is being written. The lock goes with the block that took it, so no caller
-- keeps it. No wait, which would queue ahead of a stop.
create function geekofio.steward_no_stop_in_flight() returns pg_catalog.bool
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    begin
        lock table geekofio.steward_stopping in share mode nowait;
        raise exception using errcode = 'GK001';
    exception
        when sqlstate 'GK001' then
            return true;
        when lock_not_available then
            return false;
    end;
end
$$;

-- Waits for the stops in flight, so that the next statement sees them, for as long as
-- `lock_timeout` allows. It polls, since a queued lock request would hold up the next stop.
create function geekofio.steward_await_stops() returns pg_catalog.void
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    patience pg_catalog.float8 := (
        select s.setting::pg_catalog.float8 from pg_catalog.pg_settings s
         where s.name operator(pg_catalog.=) 'lock_timeout');
    until pg_catalog.timestamptz := pg_catalog.clock_timestamp()
        operator(pg_catalog.+) pg_catalog.make_interval(
            secs => patience operator(pg_catalog./) 1000);
begin
    while not geekofio.steward_no_stop_in_flight() loop
        if patience operator(pg_catalog.>) 0
            and pg_catalog.clock_timestamp() operator(pg_catalog.>=) until
        then
            raise exception using
                errcode = 'lock_not_available',
                message = 'canceling statement due to lock timeout';
        end if;
        perform pg_catalog.pg_sleep(0.01);
    end loop;
end
$$;

-- Check-ins and resumes take turns on the gate, and wait out the stops in flight, so that a
-- resume cannot name a stop that an earlier one is still behind. Stops take no turn.
create or replace function geekofio.steward_take_turn() returns pg_catalog.trigger
    language plpgsql security definer set search_path = pg_catalog, pg_temp
as $$
begin
    if pg_catalog.current_setting('transaction_isolation')
        operator(pg_catalog.<>) 'read committed'
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'steward_write_read_committed',
            message = 'the lease and the stop record are written at read committed';
    end if;
    if tg_table_name operator(pg_catalog.=) 'steward_stop' then
        lock table geekofio.steward_stopping in row exclusive mode;
    else
        lock table geekofio.steward_gate in exclusive mode;
        perform geekofio.steward_await_stops();
    end if;
    perform pg_catalog.set_config('idle_in_transaction_session_timeout', '3s', true);
    perform pg_catalog.set_config('transaction_timeout', '10s', true);
    return null;
end
$$;

-- As in 0022, for a resume in flight, and then for the stops.
create or replace function geekofio.approval_awaits_stop() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    begin
        lock table geekofio.steward_gate in share mode;
        raise exception using errcode = 'GK001';
    exception when sqlstate 'GK001' then
        null;
    end;
    perform geekofio.steward_await_stops();
    return new;
end
$$;

-- A kind's approval records the latest stop. Stops commit in any order, so it waits for those
-- in flight. The name sorts ahead of the trigger that reads the latest stop.
create trigger agent_kind_approval_after_stops before insert on geekofio.agent_kind_approval
    for each row execute function geekofio.approval_awaits_stop();
alter table geekofio.agent_kind_approval enable always trigger agent_kind_approval_after_stops;

-- What a lease reading asks before it reads: 0 where agents may go on, 1 while a stop is being
-- written, 2 where a transaction can be prepared, since a stop's lock could then be parked past
-- its session.
create function geekofio.steward_stop_state() returns pg_catalog.int4
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    if pg_catalog.current_setting('max_prepared_transactions') operator(pg_catalog.<>) '0' then
        return 2;
    end if;
    if geekofio.steward_no_stop_in_flight() then
        return 0;
    end if;
    return 1;
end
$$;

-- How many stops there were when the steward looked. Stops are only ever added, so any other
-- count means a stop that was not seen. Null only for a resume from before the column existed.
alter table geekofio.steward_resume add column stops_reviewed pg_catalog.int8;

create or replace function geekofio.steward_resume_allowed() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    latest pg_catalog.int8;
begin
    select s.id into latest from geekofio.steward_stop s order by s.id desc limit 1;
    if (new.stop_id operator(pg_catalog.=) latest) is not true then
        raise exception using
            errcode = 'check_violation',
            constraint = 'steward_resume_latest_stop',
            message = 'a resume must name the latest stop';
    end if;
    -- The wait for stops in flight is over, so the count holds every stop with a lower id.
    if (new.stops_reviewed operator(pg_catalog.=)
        (select pg_catalog.count(*) from geekofio.steward_stop)) is not true
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'steward_resume_all_stops_reviewed',
            message = 'a stop was recorded that the resume has not counted';
    end if;
    return new;
end
$$;

-- `delete` on the table would let its holder lock it, and hold up a stop's note.
create function geekofio.kept_text_delete(kept pg_catalog.int8) returns pg_catalog.bool
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    delete from geekofio.kept_text t where t.id operator(pg_catalog.=) kept;
    return found;
end
$$;

-- A role that could execute a trigger function could attach it to a table of its own.
revoke all on function geekofio.steward_stop_by_role() from public;
revoke all on function geekofio.steward_stop_one_a_statement() from public;
revoke all on function geekofio.kept_text_named_by_stop() from public;
revoke all on function geekofio.steward_no_stop_in_flight() from public;
revoke all on function geekofio.steward_await_stops() from public;
revoke all on function geekofio.steward_stop_state() from public;
revoke all on function geekofio.kept_text_delete(pg_catalog.int8) from public;

do $$
declare
    target pg_catalog.text;
    grantee pg_catalog.text;
begin
    for target, grantee in
        select granted.target,
               coalesce(pg_catalog.quote_ident(r.rolname::pg_catalog.text), 'public')
          from (
              select 'table geekofio.steward_stopping'::pg_catalog.text as target,
                     c.relacl as acl, c.relowner as owner
                from pg_catalog.pg_class c
               where c.oid operator(pg_catalog.=)
                         'geekofio.steward_stopping'::pg_catalog.regclass::pg_catalog.oid
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=) any (array[
                         'geekofio.steward_stop_by_role()'::pg_catalog.regprocedure,
                         'geekofio.steward_stop_one_a_statement()'::pg_catalog.regprocedure,
                         'geekofio.kept_text_named_by_stop()'::pg_catalog.regprocedure,
                         'geekofio.steward_no_stop_in_flight()'::pg_catalog.regprocedure,
                         'geekofio.steward_await_stops()'::pg_catalog.regprocedure,
                         'geekofio.steward_stop_state()'::pg_catalog.regprocedure,
                         'geekofio.kept_text_delete(pg_catalog.int8)'::pg_catalog.regprocedure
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

-- An adopted role keeps nothing it was given before.
revoke all on schema geekofio from geekofio_role_holder;
revoke all on all tables in schema geekofio from geekofio_role_holder;
revoke all on all sequences in schema geekofio from geekofio_role_holder;
revoke all on all functions in schema geekofio from geekofio_role_holder;

grant execute on function geekofio.steward_stop_state() to geekofio_gateway, geekofio_steward;
revoke delete on geekofio.kept_text from geekofio_steward;
grant execute on function geekofio.kept_text_delete(pg_catalog.int8) to geekofio_steward;
grant insert (stops_reviewed) on geekofio.steward_resume to geekofio_steward;

grant usage on schema geekofio to geekofio_role_holder;
grant select on geekofio.steward_stop, geekofio.steward_resume to geekofio_role_holder;
grant insert (text_id, fingerprint) on geekofio.steward_stop to geekofio_role_holder;
grant insert (body) on geekofio.kept_text to geekofio_role_holder;
grant select (id, key, body, by_steward) on geekofio.kept_text to geekofio_role_holder;
