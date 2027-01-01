-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- Every budget is a monthly allowance. The latest row for an agent is its allowance, and each
-- month's balances are made from the allowances with ordinary ledger rows.

lock table geekofio.ledger_transaction in share row exclusive mode;

-- A budget given before this has no allowance, so the first new month would take it back.
do $$
begin
    if exists (
        select from geekofio.ledger_transaction t
         where t.kind operator(pg_catalog.=) any (array['fund', 'delegate']::pg_catalog.text[]))
    then
        raise exception using
            errcode = 'object_not_in_prerequisite_state',
            message = '0030_allowances requires a geekofio.ledger_transaction with no budgets; '
                'recreate the database';
    end if;
end
$$;

create table geekofio.agent_allowance (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    agent_id pg_catalog.int8 not null
        constraint agent_allowance_of_an_agent references geekofio.agent (id),
    monthly_micros pg_catalog.int8 not null,
    set_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    -- No role is granted the column, so the database fills it.
    top_level pg_catalog.bool not null,
    constraint agent_allowance_not_negative check (monthly_micros operator(pg_catalog.>=) 0)
);

create index agent_allowance_latest on geekofio.agent_allowance (agent_id, id);

-- Every roll reads what each account has spent while it holds every account.
create index ledger_transaction_spent
    on geekofio.ledger_transaction (from_account_id, recorded_at);
create index model_reservation_of_an_account
    on geekofio.model_reservation (account_id, reserved_at);

-- The top-level allowances, which the steward sets and the log records. Definer, so that the
-- log can write a refusal while the gateway cannot read the table.
create function geekofio.agent_allowance_top()
    returns table (id pg_catalog.int8, agent_id pg_catalog.int8,
                   monthly_micros pg_catalog.int8, set_at pg_catalog.timestamptz)
    language sql stable security definer set search_path = pg_catalog, pg_temp
as $$
    select w.id, w.agent_id, w.monthly_micros, w.set_at
      from geekofio.agent_allowance w
     where w.top_level
$$;

-- `rolled` is the month whose balances have been made, which never moves back. After a wrong
-- clock the owner repairs `month` and `total_micros` as 0010 says and sets `rolled` to
-- '-infinity', so that the next write makes the balances again. `redo` asks the same of the
-- next write when a settlement could not. The database holds no budget yet.
alter table geekofio.spending_total
    add column rolled pg_catalog.timestamptz,
    add column redo pg_catalog.bool not null default false;
update geekofio.spending_total
   set rolled = pg_catalog.date_trunc('month', pg_catalog.clock_timestamp(), 'UTC');
alter table geekofio.spending_total alter column rolled set not null;

-- What has left one account out of the budget of the month starting at `since`: its costs and
-- simulated pay, and what its open reservations of the month hold. A reservation made earlier
-- is paid from what it held, so only what it cost beyond that counts.
create function geekofio.allowance_spent(account pg_catalog.int8, since pg_catalog.timestamptz)
    returns pg_catalog.numeric
    language sql stable security invoker set search_path = pg_catalog, pg_temp
as $$
    select coalesce((
               select pg_catalog.sum(case
                          when t.reservation_id is null
                              or r.reserved_at operator(pg_catalog.>=) since
                              or t.excess_billed_micros is not null
                              then t.amount_micros
                          else greatest(
                              t.amount_micros operator(pg_catalog.-) r.amount_micros, 0)
                          end)
                 from geekofio.ledger_transaction t
                 left join geekofio.model_reservation r
                   on r.id operator(pg_catalog.=) t.reservation_id
                where t.from_account_id operator(pg_catalog.=) account
                  and t.kind operator(pg_catalog.=) any
                          (array['cost', 'simulated_pay']::pg_catalog.text[])
                  and t.recorded_at operator(pg_catalog.>=) since), 0)
           operator(pg_catalog.+)
           coalesce((
               select pg_catalog.sum(r.amount_micros)
                 from geekofio.model_reservation r
                where r.account_id operator(pg_catalog.=) account
                  and r.reserved_at operator(pg_catalog.>=) since
                  and not exists (
                      select from geekofio.model_settlement s
                       where s.reservation_id operator(pg_catalog.=) r.id)), 0)
$$;

-- What model calls made before the month starting at `since` take of its cap: what their open
-- reservations hold, and what they were charged in it out of what they held. `allowance_spent`
-- counts neither, since no budget of the month pays them.
create function geekofio.allowance_carried(since pg_catalog.timestamptz)
    returns pg_catalog.numeric
    language sql stable security invoker set search_path = pg_catalog, pg_temp
as $$
    select coalesce((
               select pg_catalog.sum(least(t.amount_micros, r.amount_micros))
                 from geekofio.ledger_transaction t
                 join geekofio.model_reservation r
                   on r.id operator(pg_catalog.=) t.reservation_id
                where t.excess_billed_micros is null
                  and t.recorded_at operator(pg_catalog.>=) since
                  and r.reserved_at operator(pg_catalog.<) since), 0)
           operator(pg_catalog.+)
           coalesce((
               select pg_catalog.sum(r.amount_micros)
                 from geekofio.model_reservation r
                where r.reserved_at operator(pg_catalog.<) since
                  and not exists (
                      select from geekofio.model_settlement s
                       where s.reservation_id operator(pg_catalog.=) r.id)), 0)
$$;

-- Every account a budget moves through, in id order as `ledger_apply` locks them.
create function geekofio.allowance_lock() returns pg_catalog.void
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    perform from geekofio.ledger_account a
      where a.kind operator(pg_catalog.=) any (array['funding', 'agent']::pg_catalog.text[])
      order by a.id
        for no key update;
end
$$;

-- Brings every free balance to what the allowances give, after what the month has spent. All
-- of it goes back to the funding source, then each agent that may act is given its allowance
-- less what it and all below it have spent, first created first, as far as there is money: for
-- a top-level agent what the cap has left, for any other what its parent holds. The month is
-- the one the caller read, or the later one already made. The caller holds the registry's lock
-- and the month's total.
create function geekofio.allowance_apply(read_month pg_catalog.timestamptz) returns pg_catalog.void
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    seen_at pg_catalog.timestamptz;
    month_start pg_catalog.timestamptz;
    source pg_catalog.int8;
    held record;
    due record;
    free pg_catalog.int8;
    room pg_catalog.numeric;
    spent pg_catalog.numeric;
    given pg_catalog.numeric;
begin
    perform geekofio.allowance_lock();
    seen_at := pg_catalog.clock_timestamp();
    -- A clock that has stepped back does not bring back what the later month has spent.
    select greatest(s.rolled, read_month) into month_start from geekofio.spending_total s;
    select a.id into source from geekofio.ledger_account a
     where a.kind operator(pg_catalog.=) 'funding';

    -- A child's account is younger than its parent's, so this moves up from the deepest.
    for held in
        select a.id, a.parent_id from geekofio.ledger_account a
         where a.kind operator(pg_catalog.=) 'agent'
         order by a.id desc
    loop
        select a.balance_micros operator(pg_catalog.-) a.reserved_micros into free
          from geekofio.ledger_account a where a.id operator(pg_catalog.=) held.id;
        if free operator(pg_catalog.>) 0 then
            insert into geekofio.ledger_transaction
                (kind, from_account_id, to_account_id, amount_micros, memo)
            values ('return', held.id, coalesce(held.parent_id, source), free,
                    'unspent allowance');
        end if;
    end loop;

    -- With no cap this is null, and nothing is given.
    select coalesce(s.cap_micros operator(pg_catalog.-) coalesce((
               select pg_catalog.sum(geekofio.allowance_spent(a.id, month_start))
                 from geekofio.ledger_account a
                where a.kind operator(pg_catalog.=) 'agent'), 0)
               operator(pg_catalog.-) geekofio.allowance_carried(month_start), 0)
      into room
      from geekofio.spending_total s;

    -- A parent is older than its child, so it has its own before the child asks.
    for due in
        select l.id as account, l.parent_id as above, latest.monthly_micros
          from geekofio.agent g
          join geekofio.ledger_account l on l.agent_uid operator(pg_catalog.=) g.uid
          join lateral (
              select w.monthly_micros from geekofio.agent_allowance w
               where w.agent_id operator(pg_catalog.=) g.id
               order by w.id desc
               limit 1) latest on true
         where g.expires_at operator(pg_catalog.>) seen_at
           and (g.parent_id is null or exists (
               select from geekofio.agent_activation v
                where v.agent_id operator(pg_catalog.=) g.id))
           and not exists (
               select from geekofio.agent_retirement r
                where r.agent_id operator(pg_catalog.=) g.id)
         order by g.id
    loop
        with recursive below as (
            select due.account as id
            union all
            select c.id from below b
              join geekofio.ledger_account c on c.parent_id operator(pg_catalog.=) b.id
        )
        select pg_catalog.sum(geekofio.allowance_spent(b.id, month_start)) into spent
          from below b;
        if due.above is null then
            given := room;
        else
            select a.balance_micros operator(pg_catalog.-) a.reserved_micros into given
              from geekofio.ledger_account a where a.id operator(pg_catalog.=) due.above;
        end if;
        -- `least` skips a null, which would leave the allowance unbounded.
        given := least(due.monthly_micros operator(pg_catalog.-) spent, coalesce(given, 0));
        if given operator(pg_catalog.>) 0 then
            insert into geekofio.ledger_transaction
                (kind, from_account_id, to_account_id, amount_micros, memo)
            values (case when due.above is null then 'fund' else 'delegate' end,
                    coalesce(due.above, source), due.account, given, 'monthly allowance');
            if due.above is null then
                room := room operator(pg_catalog.-) given;
            end if;
        end if;
    end loop;
    update geekofio.spending_total set redo = false;
end
$$;

-- Makes the month's balances if this is the first write of it, and leaves the month's total
-- locked. Definer, because its callers may write none of this.
create function geekofio.month_roll() returns pg_catalog.void
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    rolled_to pg_catalog.timestamptz;
    again pg_catalog.bool;
    this_month pg_catalog.timestamptz;
begin
    -- The registry comes before the month's total, as everywhere.
    if (select s.redo or s.rolled operator(pg_catalog.<)
               pg_catalog.date_trunc('month', pg_catalog.clock_timestamp(), 'UTC')
          from geekofio.spending_total s)
    then
        perform pg_catalog.pg_advisory_xact_lock_shared(
            pg_catalog.hashtextextended('geekofio.agent', 0));
    end if;
    select s.rolled, s.redo into rolled_to, again
      from geekofio.spending_total s for no key update;
    this_month := pg_catalog.date_trunc('month', pg_catalog.clock_timestamp(), 'UTC');
    if (again or rolled_to operator(pg_catalog.<) this_month) is not true then
        return;
    end if;
    -- The month turned during the wait for the total, so this may not wait for the registry.
    if pg_catalog.pg_try_advisory_xact_lock_shared(
            pg_catalog.hashtextextended('geekofio.agent', 0)) is not true then
        raise exception using
            errcode = 'lock_not_available',
            constraint = 'ledger_registry_free',
            message = 'the agent registry is being written';
    end if;
    perform geekofio.allowance_apply(this_month);
    update geekofio.spending_total set rolled = greatest(rolled_to, this_month);
end
$$;

-- The steward sets a top-level agent's allowance and only that, the gateway any other and only
-- those. The tables' owner may set either.
create function geekofio.agent_allowance_authorise() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    receiving geekofio.agent;
    owned pg_catalog.bool;
begin
    select * into receiving from geekofio.agent a where a.id operator(pg_catalog.=) new.agent_id;
    -- A replica session skips foreign keys.
    if not found then
        raise exception using
            errcode = 'foreign_key_violation',
            constraint = 'agent_allowance_of_an_agent',
            message = 'no such agent';
    end if;
    select current_user operator(pg_catalog.=) pg_catalog.pg_get_userbyid(c.relowner)
      into owned
      from pg_catalog.pg_class c
     where c.oid operator(pg_catalog.=) tg_relid;
    if not owned and not pg_catalog.pg_has_role(
        case when receiving.parent_id is null
             then 'geekofio_steward' else 'geekofio_gateway' end::pg_catalog.name,
        'usage')
    then
        raise exception using
            errcode = 'insufficient_privilege',
            constraint = 'agent_allowance_by_its_role',
            message = pg_catalog.format(
                'role %I may not set this agent''s allowance', current_user);
    end if;
    new.set_at := pg_catalog.clock_timestamp();
    new.top_level := receiving.parent_id is null;
    return new;
end
$$;

-- Ahead of the row's id, so that the highest id is the last allowance to commit. The gateway
-- holds accounts when it writes here, so it takes neither lock.
create function geekofio.agent_allowance_lock() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if (pg_catalog.current_setting('transaction_isolation')
            operator(pg_catalog.=) 'read committed') is not true then
        raise exception using
            errcode = 'feature_not_supported',
            message = 'an allowance is set at read committed only';
    end if;
    if pg_catalog.pg_has_role('geekofio_steward'::pg_catalog.name, 'usage') then
        perform pg_catalog.pg_advisory_xact_lock_shared(
            pg_catalog.hashtextextended('geekofio.agent', 0));
        perform geekofio.month_roll();
    end if;
    return null;
end
$$;

-- A raise of a top-level agent's allowance has to fit the cap beside what earlier months' model
-- calls take of it and what the other top-level lines hold of this month: a standing one its
-- allowance or what it has spent, whichever is more, and a retired or expired one what it spent.
create function geekofio.agent_allowance_within_cap() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    seen_at pg_catalog.timestamptz := pg_catalog.clock_timestamp();
    month_start pg_catalog.timestamptz;
    cap pg_catalog.int8;
    previous pg_catalog.int8;
    others pg_catalog.numeric;
begin
    if (select a.parent_id from geekofio.agent a
         where a.id operator(pg_catalog.=) new.agent_id) is not null
    then
        return new;
    end if;
    select w.monthly_micros into previous from geekofio.agent_allowance w
     where w.agent_id operator(pg_catalog.=) new.agent_id
     order by w.id desc
     limit 1;
    if new.monthly_micros operator(pg_catalog.<=) coalesce(previous, 0) then
        return new;
    end if;
    select s.cap_micros, greatest(s.rolled, pg_catalog.date_trunc('month', seen_at, 'UTC'))
      into cap, month_start
      from geekofio.spending_total s;
    if cap is null then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_cap_set',
            message = 'no spending cap is set';
    end if;
    with roots as (
        select g.id, l.id as account,
               g.expires_at operator(pg_catalog.>) seen_at and not exists (
                   select from geekofio.agent_retirement r
                    where r.agent_id operator(pg_catalog.=) g.id) as standing
          from geekofio.agent g
          join geekofio.ledger_account l on l.agent_uid operator(pg_catalog.=) g.uid
         where g.parent_id is null
    )
    select coalesce(pg_catalog.sum(greatest(
               case when r.standing and r.id operator(pg_catalog.<>) new.agent_id
                    then coalesce((
                        select w.monthly_micros from geekofio.agent_allowance w
                         where w.agent_id operator(pg_catalog.=) r.id
                         order by w.id desc
                         limit 1), 0)
                    else 0 end,
               -- The raised line's own spending comes out of what it is raised to.
               case when r.id operator(pg_catalog.=) new.agent_id then 0 else (
                   with recursive below as (
                       select r.account as id
                       union all
                       select c.id from below b
                         join geekofio.ledger_account c
                           on c.parent_id operator(pg_catalog.=) b.id
                   )
                   select pg_catalog.sum(geekofio.allowance_spent(b.id, month_start))
                     from below b) end)), 0)
      into others
      from roots r;
    if (new.monthly_micros::pg_catalog.numeric operator(pg_catalog.<=)
            (cap::pg_catalog.numeric operator(pg_catalog.-) others
                operator(pg_catalog.-) geekofio.allowance_carried(month_start)))
        is not true
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_allowance_within_cap',
            message = 'the top-level allowances would pass the monthly spending cap';
    end if;
    return new;
end
$$;

-- A top-level agent's new allowance applies at once, to it and to all below, also behind the
-- month made, whose spending still counts.
create function geekofio.agent_allowance_apply() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    if exists (
        select from geekofio.agent a
         where a.id operator(pg_catalog.=) new.agent_id and a.parent_id is null)
    then
        -- Ahead of the accounts, as every cost takes them. The steward holds both already, and
        -- the tables' owner may not.
        perform pg_catalog.pg_advisory_xact_lock_shared(
            pg_catalog.hashtextextended('geekofio.agent', 0));
        perform from geekofio.spending_total t for no key update;
        perform geekofio.allowance_apply(
            pg_catalog.date_trunc('month', pg_catalog.clock_timestamp(), 'UTC'));
    end if;
    return null;
end
$$;

-- As in 0010, after the registry's lock, which the new cap's allowances need.
create or replace function geekofio.spending_cap_lock() returns pg_catalog.trigger
    language plpgsql security definer set search_path = pg_catalog, pg_temp
as $$
begin
    perform pg_catalog.pg_advisory_xact_lock_shared(
        pg_catalog.hashtextextended('geekofio.agent', 0));
    perform from geekofio.spending_total t for no key update;
    return null;
end
$$;

-- A new cap covers the top-level allowances again, first created first.
create function geekofio.spending_cap_allowances() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    started pg_catalog.timestamptz;
begin
    if exists (select from geekofio.agent_allowance) then
        -- Read ahead of the balances, so that a month that turns meanwhile is still to be made.
        started := pg_catalog.date_trunc('month', pg_catalog.clock_timestamp(), 'UTC');
        perform geekofio.allowance_apply(started);
        update geekofio.spending_total set rolled = greatest(rolled, started);
    end if;
    return null;
end
$$;

-- As in 0016, after the month's balances are made, and refusing also behind the month made.
create or replace function geekofio.spending_enforce() returns pg_catalog.trigger
    language plpgsql security definer set search_path = pg_catalog, pg_temp
as $$
declare
    held geekofio.spending_total;
    written pg_catalog.timestamptz;
    this_month pg_catalog.timestamptz;
    spent pg_catalog.int8;
begin
    -- A settlement has tried this already, and may not fail for it.
    if new.reservation_id is null then
        perform geekofio.month_roll();
    end if;
    -- Every cost queues on this lock, and the clock is read only once it is held.
    select * into held from geekofio.spending_total t for no key update;
    written := pg_catalog.clock_timestamp();
    this_month := pg_catalog.date_trunc('month', written, 'UTC');

    -- A settlement is money already spent: neither a full cap nor the clock refuses it. Behind
    -- the month being spent or made, it counts in that month.
    if new.reservation_id is not null then
        this_month := greatest(held.month, held.rolled, this_month);
    else
        -- A table of allowances that cannot be read refuses.
        perform from geekofio.agent_allowance w limit 1;
    end if;
    if held.cap_micros is null then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_cap_set',
            message = 'no spending cap is set';
    end if;
    -- Starting an earlier month again would forget what the later one has spent.
    if (held.month operator(pg_catalog.<=) this_month) is not true
        or (new.reservation_id is null and held.rolled operator(pg_catalog.>) this_month)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_month_not_past',
            message = 'the database clock is behind the month already being spent';
    end if;
    spent := case when held.month operator(pg_catalog.<) this_month then 0
                  else held.total_micros end;
    -- In `numeric`, since a month past its cap leaves less than nothing. A null refuses.
    if new.reservation_id is null and (new.amount_micros::pg_catalog.numeric
            operator(pg_catalog.<=)
            ((held.cap_micros operator(pg_catalog.-) spent)::pg_catalog.numeric
                operator(pg_catalog.-) held.reserved_micros::pg_catalog.numeric))
        is not true
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_cap_not_exceeded',
            message = 'the cost would exceed the monthly spending cap';
    end if;

    update geekofio.spending_total
       set month = this_month,
           total_micros = spent operator(pg_catalog.+) new.amount_micros;
    -- Never behind the month made, whose allowances it comes out of.
    new.recorded_at := greatest(written, held.rolled);
    return new;
end
$$;

-- Simulated pay is spent from a month's balance as a cost is, so the same month is made first
-- and the same clock refuses. It is not counted against the cap.
create function geekofio.simulated_pay_month() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    written pg_catalog.timestamptz;
begin
    perform geekofio.month_roll();
    perform from geekofio.agent_allowance w limit 1;
    written := pg_catalog.clock_timestamp();
    if (select s.rolled operator(pg_catalog.<=)
               pg_catalog.date_trunc('month', written, 'UTC')
          from geekofio.spending_total s) is not true
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_month_not_past',
            message = 'the database clock is behind the month already being spent';
    end if;
    new.recorded_at := written;
    return new;
end
$$;

-- As in 0016, after the month's balances are made, and refusing also behind the month made.
create or replace function geekofio.model_reservation_allowed() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    held geekofio.spending_total;
    written pg_catalog.timestamptz;
    this_month pg_catalog.timestamptz;
    spent pg_catalog.int8;
begin
    perform geekofio.month_roll();
    perform from geekofio.agent_allowance w limit 1;
    select * into held from geekofio.spending_total t for no key update;
    written := pg_catalog.clock_timestamp();
    this_month := pg_catalog.date_trunc('month', written, 'UTC');

    if held.cap_micros is null then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_cap_set',
            message = 'no spending cap is set';
    end if;
    if (held.month operator(pg_catalog.<=) this_month) is not true
        or held.rolled operator(pg_catalog.>) this_month
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_month_not_past',
            message = 'the database clock is behind the month already being spent';
    end if;
    spent := case when held.month operator(pg_catalog.<) this_month then 0
                  else held.total_micros end;
    if (new.amount_micros::pg_catalog.numeric operator(pg_catalog.<=)
            ((held.cap_micros operator(pg_catalog.-) spent)::pg_catalog.numeric
                operator(pg_catalog.-) held.reserved_micros::pg_catalog.numeric))
        is not true
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_cap_not_exceeded',
            message = 'the reservation would exceed the monthly spending cap';
    end if;
    if not exists (
        select from geekofio.ledger_account a
         where a.id operator(pg_catalog.=) new.account_id
           and a.kind operator(pg_catalog.=) 'agent')
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'model_reservation_of_an_agent',
            message = 'money is reserved from an agent''s account only';
    end if;
    new.reserved_at := written;
    return new;
end
$$;

-- As in 0029, with the month's balances made first. What a reservation of an earlier month
-- leaves unspent is taken back, which needs every account locked ahead of any one of them.
create or replace function geekofio.model_await_retirements() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    sender pg_catalog.int8;
    reserved pg_catalog.timestamptz;
begin
    -- An older snapshot would not show a retirement committed during the wait below.
    if (pg_catalog.current_setting('transaction_isolation')
            operator(pg_catalog.=) 'read committed') is not true then
        raise exception using
            errcode = 'feature_not_supported',
            message = 'a reservation is charged or closed at read committed only';
    end if;
    perform pg_catalog.pg_advisory_xact_lock_shared(
        pg_catalog.hashtextextended('geekofio.agent', 0));
    -- A charge already made is recorded whether or not the month's balances can be.
    begin
        perform geekofio.month_roll();
    exception when others then
        raise warning 'the month''s balances were not made: %', sqlerrm;
    end;
    -- The month made cannot move while this is held, so the trigger after the settlement
    -- judges the reservation as this one does.
    perform from geekofio.spending_total t for no key update;
    select g.id, m.reserved_at into sender, reserved
      from geekofio.model_reservation m
      join geekofio.ledger_account l on l.id operator(pg_catalog.=) m.account_id
      join geekofio.agent g on g.uid operator(pg_catalog.=) l.agent_uid
     where m.id operator(pg_catalog.=) new.reservation_id;
    if reserved operator(pg_catalog.<) (select s.rolled from geekofio.spending_total s) then
        perform geekofio.allowance_lock();
    elsif exists (
        select from geekofio.agent_retirement r
         where r.agent_id operator(pg_catalog.=) sender)
    then
        perform geekofio.agent_lock_line(array[sender]);
    end if;
    return new;
end
$$;

create function geekofio.model_settlement_unspent() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    if exists (
        select from geekofio.model_reservation m, geekofio.spending_total s
         where m.id operator(pg_catalog.=) new.reservation_id
           and m.reserved_at operator(pg_catalog.<) s.rolled)
    then
        begin
            if exists (select from geekofio.agent_allowance) then
                perform geekofio.allowance_apply(
                    pg_catalog.date_trunc('month', pg_catalog.clock_timestamp(), 'UTC'));
            end if;
        exception when others then
            raise warning 'balances were not made again after a settlement: %', sqlerrm;
            update geekofio.spending_total set redo = true;
        end;
    end if;
    return null;
end
$$;

-- As in 0029, but only the owner, as which `allowance_apply` inserts, may record a `fund`. It may
-- also record a `delegate`, and return the money of any top-level agent to the funding source.
create or replace function geekofio.ledger_authorise() returns pg_catalog.trigger
    language plpgsql security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    source geekofio.ledger_account;
    target geekofio.ledger_account;
    routed pg_catalog.bool;
    owned pg_catalog.bool;
begin
    select current_user operator(pg_catalog.=) pg_catalog.pg_get_userbyid(c.relowner)
      into owned
      from pg_catalog.pg_class c
     where c.oid operator(pg_catalog.=) tg_relid;
    -- Money reaches a top-level agent only through an allowance.
    if not (owned and new.kind operator(pg_catalog.=) any
                (array['fund', 'delegate', 'return', 'cover']::pg_catalog.text[]))
        and not (new.kind operator(pg_catalog.<>) 'fund'
            and pg_catalog.pg_has_role('geekofio_gateway'::pg_catalog.name, 'usage'))
    then
        raise exception using
            errcode = 'insufficient_privilege',
            message = pg_catalog.format('role %I may not record %L', current_user, new.kind);
    end if;
    if not owned and (new.kind operator(pg_catalog.=) 'cover' or new.retirement_of is not null)
    then
        raise exception using
            errcode = 'insufficient_privilege',
            constraint = 'ledger_transaction_by_a_retirement',
            message = pg_catalog.format('role %I may not record a retirement''s', current_user);
    end if;

    select * into source from geekofio.ledger_account a
     where a.id operator(pg_catalog.=) new.from_account_id;
    select * into target from geekofio.ledger_account a
     where a.id operator(pg_catalog.=) new.to_account_id;

    routed := case
        when new.kind operator(pg_catalog.=) 'fund' then
            source.kind operator(pg_catalog.=) 'funding'
            and target.kind operator(pg_catalog.=) 'agent' and target.parent_id is null
        -- A replica session skips foreign keys, so the parent's kind is checked here too.
        when new.kind operator(pg_catalog.=) 'delegate' then
            source.kind operator(pg_catalog.=) 'agent'
            and target.parent_id operator(pg_catalog.=) source.id
        when new.kind operator(pg_catalog.=) 'return' then
            (target.kind operator(pg_catalog.=) 'agent'
                and source.parent_id operator(pg_catalog.=) target.id)
            or (owned and target.kind operator(pg_catalog.=) 'funding'
                and source.kind operator(pg_catalog.=) 'agent' and source.parent_id is null)
        -- Down one step, into a retired account.
        when new.kind operator(pg_catalog.=) 'cover' then
            target.kind operator(pg_catalog.=) 'agent'
            and (source.id operator(pg_catalog.=) target.parent_id
                or (target.parent_id is null
                    and source.kind operator(pg_catalog.=) 'funding'))
            and exists (
                select from geekofio.agent g
                  join geekofio.agent_retirement r on r.agent_id operator(pg_catalog.=) g.id
                 where g.uid operator(pg_catalog.=) target.agent_uid)
        when new.kind operator(pg_catalog.=) 'cost' then
            source.kind operator(pg_catalog.=) 'agent'
            and target.kind operator(pg_catalog.=) 'cost'
        when new.kind operator(pg_catalog.=) 'simulated_pay' then
            source.kind operator(pg_catalog.=) 'agent'
            and target.kind operator(pg_catalog.=) 'simulated_pay'
    end;
    -- A missing account or parent leaves this null, which refuses.
    if routed is not true then
        raise exception using
            errcode = 'check_violation',
            constraint = 'ledger_transaction_route',
            message = pg_catalog.format('%L cannot move money between these accounts', new.kind);
    end if;
    return new;
end
$$;

create trigger agent_allowance_lock before insert on geekofio.agent_allowance
    for each statement execute function geekofio.agent_allowance_lock();
-- Triggers fire in name order, so the role is judged before the cap is read.
create trigger agent_allowance_authorise before insert on geekofio.agent_allowance
    for each row execute function geekofio.agent_allowance_authorise();
create trigger agent_allowance_within_cap before insert on geekofio.agent_allowance
    for each row execute function geekofio.agent_allowance_within_cap();
create trigger agent_allowance_apply after insert on geekofio.agent_allowance
    for each row execute function geekofio.agent_allowance_apply();
create trigger agent_allowance_is_final
    before update or delete or truncate on geekofio.agent_allowance
    for each statement execute function geekofio.agent_is_final();
create trigger spending_cap_cover after insert on geekofio.spending_cap
    for each row execute function geekofio.spending_cap_allowances();
-- Follows the charge and a retired agent's return, by name order.
create trigger simulated_pay_month before insert on geekofio.ledger_transaction
    for each row when (new.kind operator(pg_catalog.=) 'simulated_pay')
    execute function geekofio.simulated_pay_month();
create trigger model_settlement_unspent after insert on geekofio.model_settlement
    for each row execute function geekofio.model_settlement_unspent();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.agent_allowance enable always trigger agent_allowance_lock;
alter table geekofio.agent_allowance enable always trigger agent_allowance_authorise;
alter table geekofio.agent_allowance enable always trigger agent_allowance_within_cap;
alter table geekofio.agent_allowance enable always trigger agent_allowance_apply;
alter table geekofio.agent_allowance enable always trigger agent_allowance_is_final;
alter table geekofio.spending_cap enable always trigger spending_cap_cover;
alter table geekofio.model_settlement enable always trigger model_settlement_unspent;
alter table geekofio.ledger_transaction enable always trigger simulated_pay_month;

-- The log holds one entry for each of the steward's allowances.
create unique index audit_entry_one_allowance on geekofio.audit_entry (resource)
    where action operator(pg_catalog.=) 'Geekofio::Action::"setAllowance"'
      and outcome operator(pg_catalog.=) 'allow'
      and pg_catalog.cardinality(chain) operator(pg_catalog.=) 0;

-- A role that could execute a definer trigger function could attach it to a table of its own.
revoke all on function geekofio.allowance_spent(pg_catalog.int8, pg_catalog.timestamptz)
    from public;
revoke all on function geekofio.allowance_lock() from public;
revoke all on function geekofio.allowance_carried(pg_catalog.timestamptz) from public;
revoke all on function geekofio.allowance_apply(pg_catalog.timestamptz) from public;
revoke all on function geekofio.month_roll() from public;
revoke all on function geekofio.agent_allowance_authorise() from public;
revoke all on function geekofio.agent_allowance_lock() from public;
revoke all on function geekofio.agent_allowance_within_cap() from public;
revoke all on function geekofio.agent_allowance_apply() from public;
revoke all on function geekofio.spending_cap_allowances() from public;
revoke all on function geekofio.model_settlement_unspent() from public;
revoke all on function geekofio.agent_allowance_top() from public;
revoke all on function geekofio.simulated_pay_month() from public;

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
                         'geekofio.agent_allowance'::pg_catalog.regclass,
                         'geekofio.agent_allowance_id_seq'::pg_catalog.regclass
                     ]::pg_catalog.oid[])
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=) any (array[
                         'geekofio.allowance_spent(pg_catalog.int8, pg_catalog.timestamptz)'
                             ::pg_catalog.regprocedure,
                         'geekofio.allowance_lock()'::pg_catalog.regprocedure,
                         'geekofio.allowance_carried(pg_catalog.timestamptz)'
                             ::pg_catalog.regprocedure,
                         'geekofio.allowance_apply(pg_catalog.timestamptz)'
                             ::pg_catalog.regprocedure,
                         'geekofio.month_roll()'::pg_catalog.regprocedure,
                         'geekofio.agent_allowance_authorise()'::pg_catalog.regprocedure,
                         'geekofio.agent_allowance_lock()'::pg_catalog.regprocedure,
                         'geekofio.agent_allowance_within_cap()'::pg_catalog.regprocedure,
                         'geekofio.agent_allowance_apply()'::pg_catalog.regprocedure,
                         'geekofio.spending_cap_allowances()'::pg_catalog.regprocedure,
                         'geekofio.model_settlement_unspent()'::pg_catalog.regprocedure,
                         'geekofio.agent_allowance_top()'::pg_catalog.regprocedure,
                         'geekofio.simulated_pay_month()'::pg_catalog.regprocedure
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

grant select on geekofio.agent_allowance to geekofio_gateway, geekofio_steward;
grant insert (agent_id, monthly_micros) on geekofio.agent_allowance
    to geekofio_gateway, geekofio_steward;
grant execute on function geekofio.month_roll() to geekofio_gateway, geekofio_steward;
grant execute on function geekofio.agent_allowance_top() to geekofio_gateway, geekofio_steward;

revoke insert (kind, from_account_id, to_account_id, amount_micros, memo, action_id)
    on geekofio.ledger_transaction from geekofio_steward;
