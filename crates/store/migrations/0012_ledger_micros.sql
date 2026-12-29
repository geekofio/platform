-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- Every amount of money is a count of millionths of a US dollar.

-- Renaming keeps each column's grants, constraints and trigger conditions, and a statement
-- that counts in cents does not resolve. The renames also lock out every ledger write until
-- the commit.
alter table geekofio.ledger_transaction rename column amount_cents to amount_micros;
alter table geekofio.ledger_account rename column balance to balance_micros;
alter table geekofio.spending_cap rename column cents to micros;
alter table geekofio.spending_total rename column cap_cents to cap_micros;
alter table geekofio.spending_total rename column total_cents to total_micros;

-- A cent is 10000 millionths, and this is the most cents that still fit once multiplied.
do $$
declare
    failed pg_catalog.text;
begin
    select stored.name into failed
      from (
          select 'geekofio.ledger_transaction.amount_cents'::pg_catalog.text as name,
                 t.amount_micros as held
            from geekofio.ledger_transaction t
           union all
          select 'geekofio.ledger_account.balance', a.balance_micros
            from geekofio.ledger_account a
           union all
          select 'geekofio.spending_cap.cents', c.micros from geekofio.spending_cap c
           union all
          select 'geekofio.spending_total.cap_cents', s.cap_micros from geekofio.spending_total s
           union all
          select 'geekofio.spending_total.total_cents', s.total_micros
            from geekofio.spending_total s
      ) stored
     where stored.held operator(pg_catalog.>) 922337203685477
        or stored.held operator(pg_catalog.<) '-922337203685477'::pg_catalog.int8
     limit 1;
    if failed is not null then
        raise exception using
            errcode = 'numeric_value_out_of_range',
            message = pg_catalog.format(
                '0012 cannot convert %s: it holds more than 922337203685477 cents', failed);
    end if;
end
$$;

update geekofio.ledger_transaction t
   set amount_micros = t.amount_micros operator(pg_catalog.*) 10000;
update geekofio.ledger_account a
   set balance_micros = a.balance_micros operator(pg_catalog.*) 10000;
update geekofio.spending_cap c
   set micros = c.micros operator(pg_catalog.*) 10000;
update geekofio.spending_total s
   set cap_micros = s.cap_micros operator(pg_catalog.*) 10000,
       total_micros = s.total_micros operator(pg_catalog.*) 10000;

-- The three functions below name the renamed columns in their text.
create or replace function geekofio.ledger_apply() returns pg_catalog.trigger
    language plpgsql security definer set search_path = pg_catalog, pg_temp
as $$
begin
    -- Lock in id order, so a delegation and a return between one pair cannot deadlock.
    perform from geekofio.ledger_account a
      where a.id operator(pg_catalog.=) new.from_account_id
         or a.id operator(pg_catalog.=) new.to_account_id
      order by a.id
        for no key update;
    update geekofio.ledger_account a
       set balance_micros = a.balance_micros operator(pg_catalog.-) new.amount_micros
     where a.id operator(pg_catalog.=) new.from_account_id;
    update geekofio.ledger_account a
       set balance_micros = a.balance_micros operator(pg_catalog.+) new.amount_micros
     where a.id operator(pg_catalog.=) new.to_account_id;
    return null;
end
$$;

create or replace function geekofio.spending_cap_apply() returns pg_catalog.trigger
    language plpgsql security definer set search_path = pg_catalog, pg_temp
as $$
begin
    update geekofio.spending_total set cap_micros = new.micros;
    return null;
end
$$;

create or replace function geekofio.spending_enforce() returns pg_catalog.trigger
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

    if held.cap_micros is null then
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
                  else held.total_micros end;
    -- What is left of the cap cannot overflow, as the sum could, and a null refuses.
    if (new.amount_micros operator(pg_catalog.<=) (held.cap_micros operator(pg_catalog.-) spent))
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
    new.recorded_at := written;
    return new;
end
$$;

-- Every registered agent has an account from the statement that registers it, under its
-- parent's. Definer, because no role may write an account.
create function geekofio.agent_open_account() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    insert into geekofio.ledger_account (agent_uid, parent_id)
    values (new.uid, (
        select l.id
          from geekofio.agent p
          join geekofio.ledger_account l on l.agent_uid operator(pg_catalog.=) p.uid
         where p.id operator(pg_catalog.=) new.parent_id));
    return null;
end
$$;

create trigger agent_open_account after insert on geekofio.agent
    for each row execute function geekofio.agent_open_account();
alter table geekofio.agent enable always trigger agent_open_account;

-- Creating the trigger locks out registrations until the commit, so this misses no agent.
-- A parent's id is below its child's, so its account is opened first.
do $$
declare
    missing geekofio.agent;
begin
    for missing in
        select g.* from geekofio.agent g
         where not exists (
             select from geekofio.ledger_account a
              where a.agent_uid operator(pg_catalog.=) g.uid)
         order by g.id
    loop
        insert into geekofio.ledger_account (agent_uid, parent_id)
        values (missing.uid, (
            select l.id
              from geekofio.agent p
              join geekofio.ledger_account l on l.agent_uid operator(pg_catalog.=) p.uid
             where p.id operator(pg_catalog.=) missing.parent_id));
    end loop;
end
$$;

revoke insert (agent_uid, parent_id) on geekofio.ledger_account from geekofio_gateway;

-- Money reaches only an agent that may act: it and all above it are activated, unexpired and
-- not retired, as `agents::chain` judges it. A `return` is not asked, so money can come back
-- from any agent, and a cost already incurred is always recorded.
create function geekofio.ledger_receiver_may_act() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    seen_at pg_catalog.timestamptz;
    usable pg_catalog.bool;
begin
    -- An older snapshot would not show a retirement committed during the wait below.
    if (pg_catalog.current_setting('transaction_isolation')
            operator(pg_catalog.=) 'read committed') is not true then
        raise exception using
            errcode = 'feature_not_supported',
            message = 'money is given to an agent at read committed only';
    end if;
    -- `ledger_apply` takes these locks too. They are taken first, so that a row held by
    -- another transaction never keeps a retirement waiting on the registry's lock.
    perform from geekofio.ledger_account a
      where a.id operator(pg_catalog.=) new.from_account_id
         or a.id operator(pg_catalog.=) new.to_account_id
      order by a.id
        for no key update;
    -- The registry's writers take this lock exclusively, so none commits between the look
    -- below and the end of this transaction. A try, so that no cost queues on these rows.
    if pg_catalog.pg_try_advisory_xact_lock_shared(
            pg_catalog.hashtextextended('geekofio.agent', 0)) is not true then
        raise exception using
            errcode = 'lock_not_available',
            constraint = 'ledger_registry_free',
            message = 'the agent registry is being written';
    end if;
    seen_at := pg_catalog.clock_timestamp();

    with recursive line as (
        select g.id, g.parent_id, g.expires_at
          from geekofio.ledger_account a
          join geekofio.agent g on g.uid operator(pg_catalog.=) a.agent_uid
         where a.id operator(pg_catalog.=) new.to_account_id
        union all
        select g.id, g.parent_id, g.expires_at
          from line l
          join geekofio.agent g
            on g.id operator(pg_catalog.=) l.parent_id and g.id operator(pg_catalog.<) l.id
    )
    select pg_catalog.bool_or(l.parent_id is null) and pg_catalog.bool_and(
               l.expires_at operator(pg_catalog.>) seen_at
               and (l.parent_id is null or exists (
                   select from geekofio.agent_activation v
                    where v.agent_id operator(pg_catalog.=) l.id))
               and not exists (
                   select from geekofio.agent_retirement r
                    where r.agent_id operator(pg_catalog.=) l.id))
      into usable
      from line l;
    -- A target with no agent leaves this null, which refuses.
    if usable is not true then
        raise exception using
            errcode = 'check_violation',
            constraint = 'ledger_receiver_may_act',
            message = 'the receiving agent may not act';
    end if;
    return new;
end
$$;

-- Triggers fire in name order, so `ledger_authorise` has judged the role and the route. A kind
-- added later is asked unless it is named here.
create trigger ledger_receiver_may_act before insert on geekofio.ledger_transaction
    for each row when (new.kind operator(pg_catalog.<>) 'return'
        and new.kind operator(pg_catalog.<>) 'cost'
        and new.kind operator(pg_catalog.<>) 'simulated_pay')
    execute function geekofio.ledger_receiver_may_act();
alter table geekofio.ledger_transaction enable always trigger ledger_receiver_may_act;

revoke all on function geekofio.agent_open_account() from public;
revoke all on function geekofio.ledger_receiver_may_act() from public;

do $$
declare
    target pg_catalog.text;
    grantee pg_catalog.text;
begin
    for target, grantee in
        select 'function ' operator(pg_catalog.||) p.oid::pg_catalog.regprocedure::pg_catalog.text,
               coalesce(pg_catalog.quote_ident(r.rolname::pg_catalog.text), 'public')
          from pg_catalog.pg_proc p
         cross join lateral pg_catalog.aclexplode(p.proacl) a
          left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
         where p.oid operator(pg_catalog.=) any (array[
                   'geekofio.agent_open_account()'::pg_catalog.regprocedure,
                   'geekofio.ledger_receiver_may_act()'::pg_catalog.regprocedure
               ]::pg_catalog.oid[])
           and a.grantee operator(pg_catalog.<>) p.proowner
    loop
        execute pg_catalog.format('revoke all on %s from %s', target, grantee);
    end loop;
end
$$;
