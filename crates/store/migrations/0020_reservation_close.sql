-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- A reservation the steward settled at no cost, for a call whose outcome will never be written.
create table geekofio.model_close (
    reservation_id pg_catalog.int8
        constraint model_close_once primary key
        constraint model_close_of_a_reservation
            references geekofio.model_reservation (id),
    closed_by pg_catalog.text not null,
    closed_at pg_catalog.timestamptz not null,
    reason pg_catalog.text not null,
    constraint model_close_reason_given check (
        reason operator(pg_catalog.~) '[^ \u00a0\u1680\u2000-\u200a\u202f\u205f\u3000]'),
    constraint model_close_reason_length
        check (pg_catalog.char_length(reason) operator(pg_catalog.<=) 1000),
    constraint model_close_reason_printable check (
        reason operator(pg_catalog.!~)
            '[\u0001-\u001f\u007f-\u009f\u00ad\u034f\u061c\u115f\u1160\u17b4\u17b5\u180b-\u180f\u200b-\u200f\u2028-\u202e\u2060-\u206f\u2800\u3164\ufe00-\ufe0f\ufeff\uffa0\U0001d173-\U0001d17a\U000e0000-\U000e0fff]')
);

-- Under the lock every settlement holds, so that no settlement can come between the check and
-- the close. The age is the store's `MIN_CLOSE_AGE`.
create function geekofio.model_close_allowed() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    reserved pg_catalog.timestamptz;
    written pg_catalog.timestamptz;
begin
    perform from geekofio.spending_total t for no key update;
    written := pg_catalog.clock_timestamp();
    select r.reserved_at into reserved from geekofio.model_reservation r
     where r.id operator(pg_catalog.=) new.reservation_id;
    -- A replica session skips foreign keys.
    if reserved is null then
        raise exception using
            errcode = 'foreign_key_violation',
            constraint = 'model_close_of_a_reservation',
            message = 'no such reservation to close';
    end if;
    if exists (
        select from geekofio.model_settlement s
         where s.reservation_id operator(pg_catalog.=) new.reservation_id)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'model_close_of_an_open_reservation',
            message = 'the reservation is already settled';
    end if;
    if (written operator(pg_catalog.-) reserved
            operator(pg_catalog.>=) '6 hours'::pg_catalog.interval) is not true
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'model_close_age',
            message = 'the reservation may still belong to a call in flight';
    end if;
    new.closed_by := session_user;
    new.closed_at := written;
    return new;
end
$$;

-- Definer, since the steward may not write a settlement of its own. A settlement of nothing
-- makes no ledger entry, and a cost that arrives later is recorded as its excess.
create function geekofio.model_close_settle() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    insert into geekofio.model_settlement (reservation_id, amount_micros)
    values (new.reservation_id, 0);
    return null;
end
$$;

create trigger model_close_allowed before insert on geekofio.model_close
    for each row execute function geekofio.model_close_allowed();
create trigger model_close_settle after insert on geekofio.model_close
    for each row execute function geekofio.model_close_settle();
create trigger model_close_is_final
    before update or delete or truncate on geekofio.model_close
    for each statement execute function geekofio.agent_is_final();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.model_close enable always trigger model_close_allowed;
alter table geekofio.model_close enable always trigger model_close_settle;
alter table geekofio.model_close enable always trigger model_close_is_final;

-- A role that could execute a definer trigger function could attach it to a table of its own.
revoke all on function geekofio.model_close_allowed() from public;
revoke all on function geekofio.model_close_settle() from public;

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
                         'geekofio.model_close'::pg_catalog.regclass::pg_catalog.oid
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=) any (array[
                         'geekofio.model_close_allowed()'::pg_catalog.regprocedure,
                         'geekofio.model_close_settle()'::pg_catalog.regprocedure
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

grant select on geekofio.model_close to geekofio_steward, geekofio_auditor;
grant insert (reservation_id, reason) on geekofio.model_close to geekofio_steward;
