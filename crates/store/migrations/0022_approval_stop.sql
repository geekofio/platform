-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- The latest stop there had been when the request was filed. Stops are numbered in the order they
-- commit, so any later id is a stop the request has not been through. A null counts as before
-- the first stop.
alter table geekofio.approval_request add column after_stop_id pg_catalog.int8;

create function geekofio.approval_request_after_stop() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    latest pg_catalog.int8;
begin
    select s.id into latest from geekofio.steward_stop s order by s.id desc limit 1;
    if latest is not null and not exists (
        select from geekofio.steward_resume r where r.stop_id operator(pg_catalog.=) latest)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'approval_request_while_stopped',
            message = 'the system is stopped, so nothing can be filed for approval';
    end if;
    new.after_stop_id := latest;
    return new;
end
$$;

create function geekofio.approval_request_stop_is_final() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    raise exception using
        errcode = 'restrict_violation',
        constraint = 'approval_request_after_stop_is_final',
        message = 'the stop a request was filed after cannot change';
end
$$;

-- Waits for a stop or a resume in flight, so that the next statement sees it. The lock goes with
-- the block that took it, which is rolled back, so no writer of an approval can hold up a stop.
create function geekofio.approval_awaits_stop() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    begin
        lock table geekofio.steward_gate in share mode;
        raise exception using errcode = 'GK001';
    exception when sqlstate 'GK001' then
        null;
    end;
    return new;
end
$$;

-- A stricter level would keep a snapshot from before the stop.
create function geekofio.approval_before_stop() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if pg_catalog.current_setting('transaction_isolation')
        operator(pg_catalog.<>) 'read committed'
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'approval_read_committed',
            message = 'approvals are decided and used at read committed';
    end if;
    if exists (
        select from geekofio.approval_request r, geekofio.steward_stop s
         where r.id operator(pg_catalog.=) new.request_id
           and s.id operator(pg_catalog.>) coalesce(r.after_stop_id, 0))
    then
        raise exception using
            errcode = 'check_violation',
            constraint = tg_table_name operator(pg_catalog.||) '_before_stop',
            message = 'a stop came after the request was filed';
    end if;
    return new;
end
$$;

create trigger approval_request_after_stop before insert on geekofio.approval_request
    for each row execute function geekofio.approval_request_after_stop();
create trigger approval_request_stop_is_final
    before update of after_stop_id on geekofio.approval_request
    for each statement execute function geekofio.approval_request_stop_is_final();

-- Triggers of one kind fire in the order of their names, so each wait comes before its check.
create trigger approval_decision_awaits_stop before insert on geekofio.approval_decision
    for each row execute function geekofio.approval_awaits_stop();
create trigger approval_decision_before_stop before insert on geekofio.approval_decision
    for each row execute function geekofio.approval_before_stop();
create trigger approval_use_awaits_stop before insert on geekofio.approval_use
    for each row execute function geekofio.approval_awaits_stop();
create trigger approval_use_before_stop before insert on geekofio.approval_use
    for each row execute function geekofio.approval_before_stop();
-- Again at commit, for a stop made while the transaction stayed open.
create constraint trigger approval_decision_commit_awaits_stop after insert
    on geekofio.approval_decision deferrable initially deferred
    for each row execute function geekofio.approval_awaits_stop();
create constraint trigger approval_decision_still_before_stop after insert
    on geekofio.approval_decision deferrable initially deferred
    for each row execute function geekofio.approval_before_stop();
create constraint trigger approval_use_commit_awaits_stop after insert
    on geekofio.approval_use deferrable initially deferred
    for each row execute function geekofio.approval_awaits_stop();
create constraint trigger approval_use_still_before_stop after insert
    on geekofio.approval_use deferrable initially deferred
    for each row execute function geekofio.approval_before_stop();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.approval_request enable always trigger approval_request_after_stop;
alter table geekofio.approval_request enable always trigger approval_request_stop_is_final;
alter table geekofio.approval_decision enable always trigger approval_decision_awaits_stop;
alter table geekofio.approval_decision enable always trigger approval_decision_before_stop;
alter table geekofio.approval_decision enable always trigger approval_decision_commit_awaits_stop;
alter table geekofio.approval_decision enable always trigger approval_decision_still_before_stop;
alter table geekofio.approval_use enable always trigger approval_use_awaits_stop;
alter table geekofio.approval_use enable always trigger approval_use_before_stop;
alter table geekofio.approval_use enable always trigger approval_use_commit_awaits_stop;
alter table geekofio.approval_use enable always trigger approval_use_still_before_stop;

-- A role that could execute a definer trigger function could attach it to a table of its own.
revoke all on function geekofio.approval_request_after_stop() from public;
revoke all on function geekofio.approval_request_stop_is_final() from public;
revoke all on function geekofio.approval_awaits_stop() from public;
revoke all on function geekofio.approval_before_stop() from public;

do $$
declare
    target pg_catalog.text;
    grantee pg_catalog.text;
begin
    for target, grantee in
        select p.oid::pg_catalog.regprocedure::pg_catalog.text,
               coalesce(pg_catalog.quote_ident(r.rolname::pg_catalog.text), 'public')
          from pg_catalog.pg_proc p
         cross join lateral pg_catalog.aclexplode(p.proacl) a
          left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
         where p.oid operator(pg_catalog.=) any (array[
                   'geekofio.approval_request_after_stop()'::pg_catalog.regprocedure,
                   'geekofio.approval_request_stop_is_final()'::pg_catalog.regprocedure,
                   'geekofio.approval_awaits_stop()'::pg_catalog.regprocedure,
                   'geekofio.approval_before_stop()'::pg_catalog.regprocedure
               ]::pg_catalog.oid[])
           and a.grantee operator(pg_catalog.<>) p.proowner
    loop
        execute pg_catalog.format('revoke all on function %s from %s', target, grantee);
    end loop;
end
$$;
