-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- Money is held before a model call and charged after it. A reservation is open until a
-- settlement names it, and while it is open it counts as spent against the month's cap,
-- whatever month it was made in, and against its agent's balance.

create table geekofio.model_reservation (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    account_id pg_catalog.int8 not null references geekofio.ledger_account (id),
    token pg_catalog.bytea not null,
    amount_micros pg_catalog.int8 not null,
    reserved_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    constraint model_reservation_token_once unique (token),
    constraint model_reservation_token_length
        check (pg_catalog.octet_length(token) operator(pg_catalog.=) 16),
    constraint model_reservation_amount_positive check (amount_micros operator(pg_catalog.>) 0)
);

-- What the call was billed, which is zero for one that was not. The model and the token counts
-- are the API's report, and are null where there was none.
create table geekofio.model_settlement (
    reservation_id pg_catalog.int8
        constraint model_settlement_once primary key
        constraint model_settlement_of_a_reservation
            references geekofio.model_reservation (id),
    amount_micros pg_catalog.int8 not null,
    model pg_catalog.text,
    input_tokens pg_catalog.int8,
    output_tokens pg_catalog.int8,
    cache_read_tokens pg_catalog.int8,
    cache_write_5m_tokens pg_catalog.int8,
    cache_write_1h_tokens pg_catalog.int8,
    settled_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    constraint model_settlement_amount_not_negative
        check (amount_micros operator(pg_catalog.>=) 0),
    constraint model_settlement_model_short
        check (pg_catalog.char_length(model) operator(pg_catalog.<=) 100)
);

-- What a call cost beyond what had been charged for it, such as a call whose reservation was
-- settled by hand while it was in flight. The gateway says what the call was billed in all, and
-- the database works out what is still owed, so saying it again adds nothing.
create table geekofio.model_excess (
    reservation_id pg_catalog.int8 not null
        constraint model_excess_of_a_settlement
            references geekofio.model_settlement (reservation_id),
    billed_micros pg_catalog.int8 not null,
    amount_micros pg_catalog.int8 not null,
    model pg_catalog.text,
    input_tokens pg_catalog.int8,
    output_tokens pg_catalog.int8,
    cache_read_tokens pg_catalog.int8,
    cache_write_5m_tokens pg_catalog.int8,
    cache_write_1h_tokens pg_catalog.int8,
    recorded_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    constraint model_excess_once primary key (reservation_id, billed_micros),
    constraint model_excess_amount_positive check (amount_micros operator(pg_catalog.>) 0),
    constraint model_excess_model_short
        check (pg_catalog.char_length(model) operator(pg_catalog.<=) 100)
);

-- The open amounts, kept beside what they are checked against. `overrun_micros` is how far a
-- settlement has left an account short, and only a settlement can raise it.
alter table geekofio.spending_total
    add column reserved_micros pg_catalog.int8 not null default 0,
    add constraint spending_total_reserved_not_negative
        check (reserved_micros operator(pg_catalog.>=) 0);

alter table geekofio.ledger_account
    add column reserved_micros pg_catalog.int8 not null default 0,
    add column overrun_micros pg_catalog.int8 not null default 0,
    add constraint ledger_account_reserved_not_negative
        check (reserved_micros operator(pg_catalog.>=) 0),
    add constraint ledger_account_overrun_not_negative
        check (overrun_micros operator(pg_catalog.>=) 0),
    drop constraint ledger_account_balance_not_negative,
    add constraint ledger_account_balance_not_negative check (
        kind operator(pg_catalog.=) 'funding'
        or (balance_micros operator(pg_catalog.-) reserved_micros)
            operator(pg_catalog.>=) (0::pg_catalog.int8 operator(pg_catalog.-) overrun_micros));

-- A cost that names a reservation is its settlement, or with `excess_billed_micros` what was
-- owed beyond it.
alter table geekofio.ledger_transaction
    add column reservation_id pg_catalog.int8
        constraint ledger_transaction_of_a_reservation
            references geekofio.model_reservation (id),
    add column excess_billed_micros pg_catalog.int8,
    add constraint ledger_transaction_only_a_cost_settles
        check (reservation_id is null or kind operator(pg_catalog.=) 'cost'),
    add constraint ledger_transaction_excess_of_a_reservation
        check (excess_billed_micros is null or reservation_id is not null);

create unique index ledger_transaction_settles_once
    on geekofio.ledger_transaction (reservation_id) where excess_billed_micros is null;
create unique index ledger_transaction_excess_once
    on geekofio.ledger_transaction (reservation_id, excess_billed_micros)
    where excess_billed_micros is not null;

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
    -- A settlement is money already spent, so it may leave the account short. Any other
    -- movement may only shrink what is short, so the balance check refuses it. The shortfall
    -- is worked out in `numeric`, since the funding source can hold the smallest number.
    update geekofio.ledger_account a
       set balance_micros = a.balance_micros operator(pg_catalog.-) new.amount_micros,
           overrun_micros = case
               when new.reservation_id is null then least(a.overrun_micros::pg_catalog.numeric,
                   greatest(0, a.reserved_micros::pg_catalog.numeric operator(pg_catalog.-)
                       (a.balance_micros operator(pg_catalog.-)
                           new.amount_micros)::pg_catalog.numeric))
               else greatest(0, a.reserved_micros::pg_catalog.numeric operator(pg_catalog.-)
                   (a.balance_micros operator(pg_catalog.-)
                       new.amount_micros)::pg_catalog.numeric)
           end
     where a.id operator(pg_catalog.=) new.from_account_id;
    update geekofio.ledger_account a
       set balance_micros = a.balance_micros operator(pg_catalog.+) new.amount_micros,
           overrun_micros = least(a.overrun_micros::pg_catalog.numeric,
               greatest(0, a.reserved_micros::pg_catalog.numeric operator(pg_catalog.-)
                   (a.balance_micros operator(pg_catalog.+)
                       new.amount_micros)::pg_catalog.numeric))
     where a.id operator(pg_catalog.=) new.to_account_id;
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

    -- A settlement is money already spent: neither a full cap nor the clock refuses it. Behind
    -- the month being spent, it counts in that month.
    if new.reservation_id is not null then
        this_month := greatest(held.month, this_month);
    end if;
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
    new.recorded_at := written;
    return new;
end
$$;

-- Definer, to lock the month's total and the account, which no role may write. The total is
-- locked before any account, as it is for a cost.
create function geekofio.model_reservation_allowed() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    held geekofio.spending_total;
    written pg_catalog.timestamptz;
    this_month pg_catalog.timestamptz;
    spent pg_catalog.int8;
begin
    select * into held from geekofio.spending_total t for no key update;
    written := pg_catalog.clock_timestamp();
    this_month := pg_catalog.date_trunc('month', written, 'UTC');

    if held.cap_micros is null then
        raise exception using
            errcode = 'check_violation',
            constraint = 'spending_cap_set',
            message = 'no spending cap is set';
    end if;
    if (held.month operator(pg_catalog.<=) this_month) is not true then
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

-- The balance check on the account refuses what the agent does not hold.
create function geekofio.model_reservation_hold() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    update geekofio.spending_total
       set reserved_micros = reserved_micros operator(pg_catalog.+) new.amount_micros;
    update geekofio.ledger_account a
       set reserved_micros = a.reserved_micros operator(pg_catalog.+) new.amount_micros
     where a.id operator(pg_catalog.=) new.account_id;
    return null;
end
$$;

create function geekofio.model_settlement_allowed() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    perform from geekofio.spending_total t for no key update;
    -- A replica session skips foreign keys.
    if not exists (
        select from geekofio.model_reservation r
         where r.id operator(pg_catalog.=) new.reservation_id)
    then
        raise exception using
            errcode = 'foreign_key_violation',
            constraint = 'model_settlement_of_a_reservation',
            message = 'no such reservation to settle';
    end if;
    new.settled_at := pg_catalog.clock_timestamp();
    return new;
end
$$;

create function geekofio.model_settlement_release() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    released geekofio.model_reservation;
begin
    select * into released from geekofio.model_reservation r
     where r.id operator(pg_catalog.=) new.reservation_id;
    update geekofio.spending_total
       set reserved_micros = reserved_micros operator(pg_catalog.-) released.amount_micros;
    update geekofio.ledger_account a
       set reserved_micros = a.reserved_micros operator(pg_catalog.-) released.amount_micros,
           overrun_micros = least(a.overrun_micros::pg_catalog.numeric,
               greatest(0, (a.reserved_micros operator(pg_catalog.-)
                   released.amount_micros)::pg_catalog.numeric
                   operator(pg_catalog.-) a.balance_micros::pg_catalog.numeric))
     where a.id operator(pg_catalog.=) released.account_id;
    return null;
end
$$;

-- Invoker, so that the ledger judges the role that is settling.
create function geekofio.model_settlement_charge() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    insert into geekofio.ledger_transaction
        (kind, from_account_id, to_account_id, amount_micros, memo, reservation_id)
    select 'cost', r.account_id, c.id, new.amount_micros, 'model call', r.id
      from geekofio.model_reservation r, geekofio.ledger_account c
     where r.id operator(pg_catalog.=) new.reservation_id
       and c.kind operator(pg_catalog.=) 'cost';
    if not found then
        raise exception using
            errcode = 'check_violation',
            constraint = 'model_settlement_charged',
            message = 'the settlement could not be charged';
    end if;
    return null;
end
$$;

-- Works out what is owed under the lock every settlement holds, and keeps no row if nothing is.
create function geekofio.model_excess_allowed() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    charged pg_catalog.numeric;
begin
    perform from geekofio.spending_total t for no key update;
    select s.amount_micros::pg_catalog.numeric operator(pg_catalog.+) coalesce((
               select pg_catalog.sum(e.amount_micros) from geekofio.model_excess e
                where e.reservation_id operator(pg_catalog.=) s.reservation_id), 0)
      into charged
      from geekofio.model_settlement s
     where s.reservation_id operator(pg_catalog.=) new.reservation_id;
    -- A replica session skips foreign keys.
    if charged is null then
        raise exception using
            errcode = 'foreign_key_violation',
            constraint = 'model_excess_of_a_settlement',
            message = 'nothing has settled this reservation';
    end if;
    if new.billed_micros::pg_catalog.numeric operator(pg_catalog.<=) charged then
        return null;
    end if;
    new.amount_micros := new.billed_micros::pg_catalog.numeric operator(pg_catalog.-) charged;
    new.recorded_at := pg_catalog.clock_timestamp();
    return new;
end
$$;

create function geekofio.model_excess_charge() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    insert into geekofio.ledger_transaction
        (kind, from_account_id, to_account_id, amount_micros, memo, reservation_id,
         excess_billed_micros)
    select 'cost', r.account_id, c.id, new.amount_micros, 'model call excess', r.id,
           new.billed_micros
      from geekofio.model_reservation r, geekofio.ledger_account c
     where r.id operator(pg_catalog.=) new.reservation_id
       and c.kind operator(pg_catalog.=) 'cost';
    if not found then
        raise exception using
            errcode = 'check_violation',
            constraint = 'model_excess_charged',
            message = 'the excess could not be charged';
    end if;
    return null;
end
$$;

-- A cost that skips the cap is one that a settlement or an excess asks for, against its own
-- account.
create function geekofio.settlement_asks() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if not exists (
        select from (
                select s.reservation_id, null::pg_catalog.int8 as billed, s.amount_micros
                  from geekofio.model_settlement s
                 union all
                select e.reservation_id, e.billed_micros, e.amount_micros
                  from geekofio.model_excess e) asked
          join geekofio.model_reservation r
            on r.id operator(pg_catalog.=) asked.reservation_id
         where asked.reservation_id operator(pg_catalog.=) new.reservation_id
           and (asked.billed operator(pg_catalog.=) new.excess_billed_micros
                or (asked.billed is null and new.excess_billed_micros is null))
           and asked.amount_micros operator(pg_catalog.=) new.amount_micros
           and r.account_id operator(pg_catalog.=) new.from_account_id)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'ledger_transaction_settles',
            message = 'no settlement asks for this cost';
    end if;
    return new;
end
$$;

create trigger model_reservation_allowed before insert on geekofio.model_reservation
    for each row execute function geekofio.model_reservation_allowed();
create trigger model_reservation_hold after insert on geekofio.model_reservation
    for each row execute function geekofio.model_reservation_hold();
create trigger model_settlement_allowed before insert on geekofio.model_settlement
    for each row execute function geekofio.model_settlement_allowed();
-- Triggers fire in name order, so the hold is released before the cost is recorded.
create trigger model_settlement_apply after insert on geekofio.model_settlement
    for each row execute function geekofio.model_settlement_release();
create trigger model_settlement_charge after insert on geekofio.model_settlement
    for each row when (new.amount_micros operator(pg_catalog.>) 0)
    execute function geekofio.model_settlement_charge();
create trigger model_excess_allowed before insert on geekofio.model_excess
    for each row execute function geekofio.model_excess_allowed();
create trigger model_excess_charge after insert on geekofio.model_excess
    for each row execute function geekofio.model_excess_charge();
create trigger settlement_asks before insert on geekofio.ledger_transaction
    for each row when (new.reservation_id is not null)
    execute function geekofio.settlement_asks();
create trigger model_reservation_is_final
    before update or delete or truncate on geekofio.model_reservation
    for each statement execute function geekofio.agent_is_final();
create trigger model_settlement_is_final
    before update or delete or truncate on geekofio.model_settlement
    for each statement execute function geekofio.agent_is_final();
create trigger model_excess_is_final
    before update or delete or truncate on geekofio.model_excess
    for each statement execute function geekofio.agent_is_final();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.model_reservation enable always trigger model_reservation_allowed;
alter table geekofio.model_reservation enable always trigger model_reservation_hold;
alter table geekofio.model_settlement enable always trigger model_settlement_allowed;
alter table geekofio.model_settlement enable always trigger model_settlement_apply;
alter table geekofio.model_settlement enable always trigger model_settlement_charge;
alter table geekofio.ledger_transaction enable always trigger settlement_asks;
alter table geekofio.model_reservation enable always trigger model_reservation_is_final;
alter table geekofio.model_settlement enable always trigger model_settlement_is_final;
alter table geekofio.model_excess enable always trigger model_excess_allowed;
alter table geekofio.model_excess enable always trigger model_excess_charge;
alter table geekofio.model_excess enable always trigger model_excess_is_final;

revoke all on function geekofio.model_excess_allowed() from public;
revoke all on function geekofio.model_excess_charge() from public;
revoke all on function geekofio.model_reservation_allowed() from public;
revoke all on function geekofio.model_reservation_hold() from public;
revoke all on function geekofio.model_settlement_allowed() from public;
revoke all on function geekofio.model_settlement_release() from public;
revoke all on function geekofio.model_settlement_charge() from public;
revoke all on function geekofio.settlement_asks() from public;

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
                         'geekofio.model_reservation'::pg_catalog.regclass,
                         'geekofio.model_reservation_id_seq'::pg_catalog.regclass,
                         'geekofio.model_settlement'::pg_catalog.regclass,
                         'geekofio.model_excess'::pg_catalog.regclass
                     ]::pg_catalog.oid[])
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=) any (array[
                         'geekofio.model_excess_allowed()'::pg_catalog.regprocedure,
                         'geekofio.model_excess_charge()'::pg_catalog.regprocedure,
                         'geekofio.model_reservation_allowed()'::pg_catalog.regprocedure,
                         'geekofio.model_reservation_hold()'::pg_catalog.regprocedure,
                         'geekofio.model_settlement_allowed()'::pg_catalog.regprocedure,
                         'geekofio.model_settlement_release()'::pg_catalog.regprocedure,
                         'geekofio.model_settlement_charge()'::pg_catalog.regprocedure,
                         'geekofio.settlement_asks()'::pg_catalog.regprocedure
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

grant select on geekofio.model_reservation, geekofio.model_settlement, geekofio.model_excess
    to geekofio_gateway, geekofio_steward;
grant insert (account_id, token, amount_micros) on geekofio.model_reservation
    to geekofio_gateway;
grant insert (reservation_id, amount_micros, model, input_tokens, output_tokens,
              cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens)
    on geekofio.model_settlement to geekofio_gateway;
grant insert (reservation_id, billed_micros, model, input_tokens, output_tokens,
              cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens)
    on geekofio.model_excess to geekofio_gateway;
grant insert (reservation_id, excess_billed_micros)
    on geekofio.ledger_transaction to geekofio_gateway;
