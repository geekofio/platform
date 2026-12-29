-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- Writers of the lease and the stop record take turns on this table. Nothing is stored in it, and
-- with no grant on it no other role can hold the lock.
create table geekofio.steward_gate ();

-- The system is stopped while the latest stop, by id, has no resume.
create table geekofio.steward_stop (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    stopped_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    note pg_catalog.text,
    constraint steward_stop_note_given check (
        note operator(pg_catalog.~) '[^ \u00a0\u1680\u2000-\u200a\u202f\u205f\u3000]'),
    constraint steward_stop_note_length
        check (pg_catalog.char_length(note) operator(pg_catalog.<=) 500),
    -- Controls, and the characters that hide or reorder text.
    constraint steward_stop_note_printable check (
        note operator(pg_catalog.!~)
            '[\u0001-\u001f\u007f-\u009f\u00ad\u034f\u061c\u115f\u1160\u17b4\u17b5\u180b-\u180f\u200b-\u200f\u2028-\u202e\u2060-\u206f\u2800\u3164\ufe00-\ufe0f\ufeff\uffa0\U0001d173-\U0001d17a\U000e0000-\U000e0fff]')
);

create table geekofio.steward_resume (
    stop_id pg_catalog.int8 not null primary key references geekofio.steward_stop (id),
    resumed_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    reason pg_catalog.text not null,
    constraint steward_resume_reason_given check (
        reason operator(pg_catalog.~) '[^ \u00a0\u1680\u2000-\u200a\u202f\u205f\u3000]'),
    constraint steward_resume_reason_length
        check (pg_catalog.char_length(reason) operator(pg_catalog.<=) 1000),
    constraint steward_resume_reason_printable check (
        reason operator(pg_catalog.!~)
            '[\u0001-\u001f\u007f-\u009f\u00ad\u034f\u061c\u115f\u1160\u17b4\u17b5\u180b-\u180f\u200b-\u200f\u2028-\u202e\u2060-\u206f\u2800\u3164\ufe00-\ufe0f\ufeff\uffa0\U0001d173-\U0001d17a\U000e0000-\U000e0fff]')
);

-- The latest stop a check-in was made after. A check-in from before a stop holds no lease.
alter table geekofio.steward_check_in add column after_stop_id pg_catalog.int8;

-- Lock order: the table being written, then `steward_gate`. It runs before the statement draws
-- an id or reads the clock, and a stricter level would keep a snapshot from before the wait.
create function geekofio.steward_take_turn() returns pg_catalog.trigger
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
    lock table geekofio.steward_gate in exclusive mode;
    return null;
end
$$;

create function geekofio.steward_stop_allowed() returns pg_catalog.trigger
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
            constraint = 'steward_stop_not_stopped',
            message = 'the system is already stopped';
    end if;
    return new;
end
$$;

create function geekofio.steward_resume_allowed() returns pg_catalog.trigger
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
    return new;
end
$$;

create function geekofio.steward_check_in_allowed() returns pg_catalog.trigger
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
            constraint = 'steward_check_in_not_stopped',
            message = 'the system is stopped, and only a resume ends a stop';
    end if;
    new.after_stop_id := latest;
    return new;
end
$$;

create function geekofio.steward_record_is_final() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    raise exception using
        errcode = 'restrict_violation',
        message = 'the record of stops and resumes is append only';
end
$$;

create trigger steward_take_turn before insert on geekofio.steward_check_in
    for each statement execute function geekofio.steward_take_turn();
create trigger steward_take_turn before insert on geekofio.steward_stop
    for each statement execute function geekofio.steward_take_turn();
create trigger steward_take_turn before insert on geekofio.steward_resume
    for each statement execute function geekofio.steward_take_turn();
create trigger steward_check_in_allowed before insert on geekofio.steward_check_in
    for each row execute function geekofio.steward_check_in_allowed();
create trigger steward_stop_allowed before insert on geekofio.steward_stop
    for each row execute function geekofio.steward_stop_allowed();
create trigger steward_resume_allowed before insert on geekofio.steward_resume
    for each row execute function geekofio.steward_resume_allowed();
create trigger steward_stop_is_final before update or delete or truncate on geekofio.steward_stop
    for each statement execute function geekofio.steward_record_is_final();
create trigger steward_resume_is_final
    before update or delete or truncate on geekofio.steward_resume
    for each statement execute function geekofio.steward_record_is_final();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.steward_check_in enable always trigger steward_take_turn;
alter table geekofio.steward_stop enable always trigger steward_take_turn;
alter table geekofio.steward_resume enable always trigger steward_take_turn;
alter table geekofio.steward_check_in enable always trigger steward_check_in_allowed;
alter table geekofio.steward_stop enable always trigger steward_stop_allowed;
alter table geekofio.steward_resume enable always trigger steward_resume_allowed;
alter table geekofio.steward_stop enable always trigger steward_stop_is_final;
alter table geekofio.steward_resume enable always trigger steward_resume_is_final;

-- The log holds one entry for each stop and each resume.
create unique index audit_entry_one_per_steward_act on geekofio.audit_entry (resource, action)
    where action operator(pg_catalog.=) 'Geekofio::Action::"stopSystem"'
       or action operator(pg_catalog.=) 'Geekofio::Action::"resumeSystem"';

alter table geekofio.audit_entry
    drop constraint audit_entry_reason_known,
    add constraint audit_entry_reason_known check (
        reason operator(pg_catalog.=) any (array[
            'lease_lapsed', 'empty_chain', 'invalid_request', 'invalid_entities',
            'missing_entity', 'unreadable_value', 'evaluation_error', 'not_permitted',
            'context_too_deep', 'context_too_large', 'context_extension', 'invalid_context',
            'entity_too_deep', 'entity_extension', 'invalid_identifier', 'invalid_amount',
            'unknown_agent', 'proposed_agent', 'retired_agent', 'expired_agent',
            'registry_unreadable', 'registry_refused', 'ledger_unreadable',
            'foreign_proposal', 'over_budget', 'overtaken',
            'unclaimed', 'lease_unreadable', 'forbidden_action', 'forbidden_permitted',
            'stopped'
        ]::pg_catalog.text[]));

-- A role that could execute a definer trigger function could attach it to a table of its own.
revoke all on function geekofio.steward_take_turn() from public;
revoke all on function geekofio.steward_stop_allowed() from public;
revoke all on function geekofio.steward_resume_allowed() from public;
revoke all on function geekofio.steward_check_in_allowed() from public;
revoke all on function geekofio.steward_record_is_final() from public;

do $$
declare
    target pg_catalog.text;
    grantee pg_catalog.text;
begin
    for target, grantee in
        select granted.target,
               coalesce(pg_catalog.quote_ident(r.rolname::pg_catalog.text), 'public')
          from (
              select case when c.relkind operator(pg_catalog.=) 'S' then 'sequence ' else 'table ' end
                         operator(pg_catalog.||)
                         c.oid::pg_catalog.regclass::pg_catalog.text as target,
                     c.relacl as acl, c.relowner as owner
                from pg_catalog.pg_class c
               where c.oid operator(pg_catalog.=) any (array[
                         'geekofio.steward_gate'::pg_catalog.regclass,
                         'geekofio.steward_stop'::pg_catalog.regclass,
                         'geekofio.steward_stop_id_seq'::pg_catalog.regclass,
                         'geekofio.steward_resume'::pg_catalog.regclass
                     ]::pg_catalog.oid[])
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=) any (array[
                         'geekofio.steward_take_turn()'::pg_catalog.regprocedure,
                         'geekofio.steward_stop_allowed()'::pg_catalog.regprocedure,
                         'geekofio.steward_resume_allowed()'::pg_catalog.regprocedure,
                         'geekofio.steward_check_in_allowed()'::pg_catalog.regprocedure,
                         'geekofio.steward_record_is_final()'::pg_catalog.regprocedure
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

grant select on geekofio.steward_stop, geekofio.steward_resume
    to geekofio_gateway, geekofio_steward, geekofio_auditor;
grant insert (note) on geekofio.steward_stop to geekofio_steward;
grant insert (stop_id, reason) on geekofio.steward_resume to geekofio_steward;
