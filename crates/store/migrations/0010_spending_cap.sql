-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- The latest row is the cap. It covers `cost` rows only, so the steward sets it to the charter's
-- cap minus the fixed costs, which are not spent through the ledger.
create table geekofio.spending_cap (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    set_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    cents pg_catalog.int8 not null,
    constraint spending_cap_not_negative check (cents operator(pg_catalog.>=) 0)
);

-- One row holds the cap in force and one month's total. A cost takes both from the row it locks,
-- so a transaction with an old snapshot fails to serialize rather than read an old cap or total.
-- For a `month` ahead of the clock, the owner sets this month and sums every cost stamped from its start on.
create table geekofio.spending_total (
    only_row pg_catalog.bool not null default true primary key,
    cap_cents pg_catalog.int8,
    month pg_catalog.timestamptz not null,
    total_cents pg_catalog.int8 not null,
    constraint spending_total_one_row check (only_row)
);

-- Locked before the statement draws an id, so the highest id is the last cap to commit.
create function geekofio.spending_cap_lock() returns pg_catalog.trigger
    language plpgsql security definer set search_path = pg_catalog, pg_temp
as $$
begin
    perform from geekofio.spending_total t for no key update;
    return null;
end
$$;

create function geekofio.spending_cap_apply() returns pg_catalog.trigger
    language plpgsql security definer set search_path = pg_catalog, pg_temp
as $$
begin
    update geekofio.spending_total set cap_cents = new.cents;
    return null;
end
$$;

create function geekofio.spending_enforce() returns pg_catalog.trigger
    language plpgsql security definer set search_path = pg_catalog, pg_temp
as $$
declare
    held geekofio.spending_total;
    written pg_catalog.timestamptz;
    this_month pg_catalog.timestamptz;
    spent pg_catalog.int8;
begin
    -- Every cost queues on this lock, and the clock is read only once it is held.
    select * into held from geekofio.spending_total t for no key update;
    written := pg_catalog.clock_timestamp();
    this_month := pg_catalog.date_trunc('month', written, 'UTC');

    if held.cap_cents is null then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_cap_set',
            message = 'no spending cap is set';
    end if;
    -- Starting an earlier month again would forget what the later one has spent.
    if (held.month operator(pg_catalog.<=) this_month) is not true then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_month_not_past',
            message = 'the database clock is behind the month already being spent';
    end if;
    spent := case when held.month operator(pg_catalog.<) this_month then 0
                  else held.total_cents end;
    -- What is left of the cap cannot overflow, as the sum could, and a null refuses.
    if (new.amount_cents operator(pg_catalog.<=) (held.cap_cents operator(pg_catalog.-) spent))
        is not true
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_cap_not_exceeded',
            message = 'the cost would exceed the monthly spending cap';
    end if;

    update geekofio.spending_total
       set month = this_month,
           total_cents = spent operator(pg_catalog.+) new.amount_cents;
    new.recorded_at := written;
    return new;
end
$$;

create trigger spending_cap_lock before insert on geekofio.spending_cap
    for each statement execute function geekofio.spending_cap_lock();
create trigger spending_cap_apply after insert on geekofio.spending_cap
    for each row execute function geekofio.spending_cap_apply();
-- Triggers fire in name order, so `ledger_authorise` has judged the role and the route.
create trigger spending_enforce before insert on geekofio.ledger_transaction
    for each row when (new.kind operator(pg_catalog.=) 'cost' and new.amount_cents is not null)
    execute function geekofio.spending_enforce();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.spending_cap enable always trigger spending_cap_lock;
alter table geekofio.spending_cap enable always trigger spending_cap_apply;
alter table geekofio.ledger_transaction enable always trigger spending_enforce;

-- Creating the trigger locks out ledger writes until the commit, so this misses no cost.
insert into geekofio.spending_total (month, total_cents)
select m.start, coalesce(pg_catalog.sum(t.amount_cents), 0)::pg_catalog.int8
  from (select pg_catalog.date_trunc('month', pg_catalog.clock_timestamp(), 'UTC') as start) m
  left join geekofio.ledger_transaction t
    on t.kind operator(pg_catalog.=) 'cost'
   and t.recorded_at operator(pg_catalog.>=) m.start
 group by m.start;

-- A role that could execute a definer trigger function could attach it to a table of its own.
revoke all on function geekofio.spending_cap_lock() from public;
revoke all on function geekofio.spending_cap_apply() from public;
revoke all on function geekofio.spending_enforce() from public;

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
                         'geekofio.spending_cap'::pg_catalog.regclass,
                         'geekofio.spending_cap_id_seq'::pg_catalog.regclass,
                         'geekofio.spending_total'::pg_catalog.regclass
                     ]::pg_catalog.oid[])
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=) any (array[
                         'geekofio.spending_cap_lock()'::pg_catalog.regprocedure,
                         'geekofio.spending_cap_apply()'::pg_catalog.regprocedure,
                         'geekofio.spending_enforce()'::pg_catalog.regprocedure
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

grant select on geekofio.spending_cap, geekofio.spending_total
    to geekofio_gateway, geekofio_steward;
grant insert (cents) on geekofio.spending_cap to geekofio_steward;
