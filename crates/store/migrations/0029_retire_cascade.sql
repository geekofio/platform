-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- Retiring an agent retires every agent below it, whoever retires it, an agent past its expiry
-- is retired too, and what they have not spent or set aside goes back.

-- A retirement made before this left the agents below it unretired and their money with them.
do $$
begin
    if exists (select from geekofio.agent_retirement) then
        raise exception using
            errcode = 'object_not_in_prerequisite_state',
            message = '0029_retire_cascade requires an empty geekofio.agent_retirement';
    end if;
end
$$;

-- No role is granted the column, so the database fills it.
alter table geekofio.agent_retirement
    add column reason pg_catalog.text not null
        constraint agent_retirement_reason check (reason operator(pg_catalog.=) any
            (array['parent', 'lease_holder', 'ancestor', 'expired', 'withdrawn']
                ::pg_catalog.text[]));

-- The retired agent whose row started the cascade, which is the agent itself for one retired
-- directly. No role is granted the column.
alter table geekofio.agent_retirement
    add column cause_id pg_catalog.int8 not null
        constraint agent_retirement_cause_is_an_agent references geekofio.agent (id);

-- `cover` is `return` turned round: what a retired agent spent beyond what it held, charged to
-- the account above it. A movement a retirement makes names the retirement.
alter table geekofio.ledger_transaction
    drop constraint ledger_transaction_kind,
    add constraint ledger_transaction_kind check (kind operator(pg_catalog.=) any
        (array['fund', 'delegate', 'return', 'cover', 'cost', 'simulated_pay']
            ::pg_catalog.text[])),
    add column retirement_of pg_catalog.int8
        constraint ledger_transaction_of_a_retirement
            references geekofio.agent_retirement (agent_id),
    add constraint ledger_transaction_only_a_return_or_cover_names_a_retirement check (
        retirement_of is null
        or kind operator(pg_catalog.=) any (array['return', 'cover']::pg_catalog.text[]));

-- The steward retires a top-level agent and only that, the gateway any other and only those.
-- The tables' owner is the role the two definer functions below insert as.
create or replace function geekofio.agent_retirement_allowed() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    retiring geekofio.agent;
    owned pg_catalog.bool;
begin
    select * into retiring from geekofio.agent a where a.id operator(pg_catalog.=) new.agent_id;
    -- A replica session skips foreign keys, and a row for an id not yet used would wait for it.
    if not found then
        raise exception using
            errcode = 'foreign_key_violation',
            constraint = 'agent_retirement_of_an_agent',
            message = 'no such agent to retire';
    end if;
    select current_user operator(pg_catalog.=) pg_catalog.pg_get_userbyid(c.relowner)
      into owned
      from pg_catalog.pg_class c
     where c.oid operator(pg_catalog.=) tg_relid;
    if not owned and not pg_catalog.pg_has_role(
        case when retiring.parent_id is null
             then 'geekofio_steward' else 'geekofio_gateway' end::pg_catalog.name,
        'usage')
    then
        raise exception using
            errcode = 'insufficient_privilege',
            constraint = 'agent_retirement_by_its_role',
            message = pg_catalog.format('role %I may not retire this agent', current_user);
    end if;
    -- Any role can insert from a trigger of its own, so depth alone does not mean the cascade.
    new.reason := case
        when retiring.expires_at operator(pg_catalog.<=) pg_catalog.clock_timestamp()
            then 'expired'
        when owned and pg_catalog.pg_trigger_depth() operator(pg_catalog.>) 1 then 'ancestor'
        when retiring.parent_id is null then 'lease_holder'
        -- A subordinate that never started.
        when not exists (
            select from geekofio.agent_activation v
             where v.agent_id operator(pg_catalog.=) retiring.id) then 'withdrawn'
        else 'parent'
    end;
    new.cause_id := new.agent_id;
    if owned and pg_catalog.pg_trigger_depth() operator(pg_catalog.>) 1 then
        new.cause_id := coalesce(
            (select r.cause_id from geekofio.agent_retirement r
              where r.agent_id operator(pg_catalog.=) retiring.parent_id),
            new.agent_id);
    end if;
    return new;
end
$$;

-- While an agent is retired, its account is brought to nothing: what it has free goes to the
-- account above it, and what it lacks comes from there, which may leave that one short. Above a
-- top-level agent is the funding source it was funded from. The caller holds the locks.
create function geekofio.agent_send_up(sender pg_catalog.int8) returns pg_catalog.void
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    climbing pg_catalog.int8 := sender;
    cause pg_catalog.int8;
    account geekofio.ledger_account;
    above pg_catalog.int8;
    free pg_catalog.int8;
begin
    loop
        select r.cause_id into cause from geekofio.agent_retirement r
         where r.agent_id operator(pg_catalog.=) climbing;
        exit when not found;
        select l.* into account
          from geekofio.agent g
          join geekofio.ledger_account l on l.agent_uid operator(pg_catalog.=) g.uid
         where g.id operator(pg_catalog.=) climbing;
        select t.id into above from geekofio.ledger_account t
         where case when account.parent_id is null
                    then t.kind operator(pg_catalog.=) 'funding'
                    else t.id operator(pg_catalog.=) account.parent_id end;
        free := geekofio.ledger_hold_return(account.agent_uid);
        if free operator(pg_catalog.>) 0 then
            insert into geekofio.ledger_transaction
                (kind, from_account_id, to_account_id, amount_micros, memo, retirement_of)
            values ('return', account.id, above, free, 'returned at retirement', cause);
        elsif free operator(pg_catalog.<) 0 then
            insert into geekofio.ledger_transaction
                (kind, from_account_id, to_account_id, amount_micros, memo, retirement_of)
            values ('cover', above, account.id,
                    operator(pg_catalog.-) free, 'spent beyond what it held', cause);
        end if;
        select g.parent_id into climbing
          from geekofio.agent g where g.id operator(pg_catalog.=) climbing;
    end loop;
end
$$;

-- Locks, in id order as `ledger_apply` locks them, every account money can move through from
-- these agents: theirs, each retired agent's above, and the first that is not retired, or the
-- funding source above a retired top-level agent.
create function geekofio.agent_lock_line(agents pg_catalog.int8[]) returns pg_catalog.void
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    perform from geekofio.ledger_account a
      where a.id operator(pg_catalog.=) any (array(
                with recursive line as (
                    select g.id, g.uid, g.parent_id from geekofio.agent g
                     where g.id operator(pg_catalog.=) any (agents)
                    union
                    select p.id, p.uid, p.parent_id from line l
                      join geekofio.agent p on p.id operator(pg_catalog.=) l.parent_id
                     where exists (
                               select from geekofio.agent_retirement r
                                where r.agent_id operator(pg_catalog.=) l.id)
                )
                select x.id from line l
                  join geekofio.ledger_account x on x.agent_uid operator(pg_catalog.=) l.uid
                union
                select f.id from line l
                  join geekofio.agent_retirement r on r.agent_id operator(pg_catalog.=) l.id
                  join geekofio.ledger_account f on f.kind operator(pg_catalog.=) 'funding'
                 where l.parent_id is null
            ))
      order by a.id
        for no key update;
end
$$;

-- Each insert retires the next level down before it returns anything, so money moves up from
-- the deepest agents first. Definer, because the roles that retire may not write the rest.
create function geekofio.agent_retirement_cascade() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    sender pg_catalog.int8;
begin
    -- A statement that inserted nothing fires this too, and would go on for ever.
    if not exists (select from retired) then
        return null;
    end if;
    perform geekofio.agent_lock_line(array(
        with recursive below as (
            select r.agent_id as id from retired r
            union
            select c.id from below b
              join geekofio.agent c on c.parent_id operator(pg_catalog.=) b.id
        )
        select b.id from below b));
    insert into geekofio.agent_retirement (agent_id)
    select c.id from geekofio.agent c
      join retired r on r.agent_id operator(pg_catalog.=) c.parent_id
     where not exists (
               select from geekofio.agent_retirement x
                where x.agent_id operator(pg_catalog.=) c.id)
     order by c.id;
    -- One statement may retire an agent and one below it, so the deepest goes first.
    for sender in
        select g.id from retired r
          join geekofio.agent g on g.id operator(pg_catalog.=) r.agent_id
         order by g.depth desc, g.id
    loop
        perform geekofio.agent_send_up(sender);
    end loop;
    return null;
end
$$;

-- Ahead of the settlement's or the close's own locks. A retirement under way ends first and
-- none starts until this transaction ends, and a retired agent's accounts are then locked in
-- id order before any is touched. The registry comes before the month's total, as everywhere.
create function geekofio.model_await_retirements() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    sender pg_catalog.int8;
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
    perform from geekofio.spending_total t for no key update;
    select g.id into sender
      from geekofio.model_reservation m
      join geekofio.ledger_account l on l.id operator(pg_catalog.=) m.account_id
      join geekofio.agent g on g.uid operator(pg_catalog.=) l.agent_uid
     where m.id operator(pg_catalog.=) new.reservation_id;
    if exists (
        select from geekofio.agent_retirement r
         where r.agent_id operator(pg_catalog.=) sender)
    then
        perform geekofio.agent_lock_line(array[sender]);
    end if;
    return new;
end
$$;

-- What a settlement or a close frees in a retired account goes on up, and what a cost leaves
-- it short comes down, to and from the nearest agent that is not retired.
create function geekofio.model_send_up() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    sender pg_catalog.int8;
begin
    select g.id into sender
      from geekofio.model_reservation m
      join geekofio.ledger_account l on l.id operator(pg_catalog.=) m.account_id
      join geekofio.agent g on g.uid operator(pg_catalog.=) l.agent_uid
     where m.id operator(pg_catalog.=) new.reservation_id;
    perform geekofio.agent_send_up(sender);
    return null;
end
$$;

-- Retires every agent past its expiry and not yet retired, its subtree with it.
create function geekofio.agent_retire_expired() returns pg_catalog.void
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    -- Read once, so that a parent and a child are judged at the same moment.
    seen_at pg_catalog.timestamptz := pg_catalog.clock_timestamp();
begin
    -- Every call runs this, so the registry is locked only when there is something to retire.
    if not exists (
        select from geekofio.agent a
         where a.expires_at operator(pg_catalog.<=) seen_at
           and not exists (
               select from geekofio.agent_retirement r
                where r.agent_id operator(pg_catalog.=) a.id))
    then
        return;
    end if;
    perform pg_catalog.pg_advisory_xact_lock(
        pg_catalog.hashtextextended('geekofio.agent', 0));
    -- The highest of each expired line. The cascade takes those below.
    insert into geekofio.agent_retirement (agent_id)
    select a.id from geekofio.agent a
     where a.expires_at operator(pg_catalog.<=) seen_at
       and not exists (
           select from geekofio.agent_retirement r
            where r.agent_id operator(pg_catalog.=) a.id)
       and not exists (
           select from geekofio.agent p
            where p.id operator(pg_catalog.=) a.parent_id
              and p.expires_at operator(pg_catalog.<=) seen_at
              and not exists (
                  select from geekofio.agent_retirement r
                   where r.agent_id operator(pg_catalog.=) p.id))
     order by a.id;
end
$$;

-- As in 0003, with these for the owner, as which the functions above insert: it may record a
-- `return`, and only it may send a retired top-level agent's money to the funding source,
-- record a `cover`, or name a retirement.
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
    if not pg_catalog.pg_has_role(
        case when new.kind operator(pg_catalog.=) 'fund'
             then 'geekofio_steward' else 'geekofio_gateway' end::pg_catalog.name,
        'usage')
        and not (owned and new.kind operator(pg_catalog.=) any
                     (array['return', 'cover']::pg_catalog.text[]))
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
                and source.kind operator(pg_catalog.=) 'agent' and source.parent_id is null
                and exists (
                    select from geekofio.agent g
                      join geekofio.agent_retirement r
                        on r.agent_id operator(pg_catalog.=) g.id
                     where g.uid operator(pg_catalog.=) source.agent_uid))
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

-- As in 0016, but a `cover` is money already spent, as a settlement is, so it may leave the
-- agent it comes from short.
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
               when new.reservation_id is null
                   and not (new.kind operator(pg_catalog.=) 'cover'
                       and a.kind operator(pg_catalog.=) 'agent')
               then least(a.overrun_micros::pg_catalog.numeric,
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

-- As in 0012, with `cover` among those not asked: it only makes good what was spent.
create or replace trigger ledger_receiver_may_act before insert on geekofio.ledger_transaction
    for each row when (new.kind operator(pg_catalog.<>) 'return'
        and new.kind operator(pg_catalog.<>) 'cover'
        and new.kind operator(pg_catalog.<>) 'cost'
        and new.kind operator(pg_catalog.<>) 'simulated_pay')
    execute function geekofio.ledger_receiver_may_act();
alter table geekofio.ledger_transaction enable always trigger ledger_receiver_may_act;

create trigger agent_retirement_cascade after insert on geekofio.agent_retirement
    referencing new table as retired
    for each statement execute function geekofio.agent_retirement_cascade();
-- Triggers fire in name order: each `after_retirements` comes ahead of its table's `allowed`,
-- and each `return` follows its `charge`.
create trigger model_close_after_retirements before insert on geekofio.model_close
    for each row execute function geekofio.model_await_retirements();
create trigger model_settlement_after_retirements before insert on geekofio.model_settlement
    for each row execute function geekofio.model_await_retirements();
create trigger model_excess_after_retirements before insert on geekofio.model_excess
    for each row execute function geekofio.model_await_retirements();
create trigger model_settlement_return after insert on geekofio.model_settlement
    for each row execute function geekofio.model_send_up();
create trigger model_excess_return after insert on geekofio.model_excess
    for each row execute function geekofio.model_send_up();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.agent_retirement enable always trigger agent_retirement_cascade;
alter table geekofio.model_settlement enable always trigger model_settlement_return;
alter table geekofio.model_settlement enable always trigger model_settlement_after_retirements;
alter table geekofio.model_close enable always trigger model_close_after_retirements;
alter table geekofio.model_excess enable always trigger model_excess_after_retirements;
alter table geekofio.model_excess enable always trigger model_excess_return;

-- The log holds one entry for each retired agent. As for a kind, only an entry with an empty
-- chain that is allowed takes its place.
create unique index audit_entry_one_agent_retirement on geekofio.audit_entry (resource)
    where action operator(pg_catalog.=) 'Geekofio::Action::"retireAgent"'
      and outcome operator(pg_catalog.=) 'allow'
      and pg_catalog.cardinality(chain) operator(pg_catalog.=) 0;

revoke all on function geekofio.agent_send_up(pg_catalog.int8) from public;
revoke all on function geekofio.agent_lock_line(pg_catalog.int8[]) from public;
revoke all on function geekofio.model_await_retirements() from public;
revoke all on function geekofio.agent_retirement_cascade() from public;
revoke all on function geekofio.model_send_up() from public;
revoke all on function geekofio.agent_retire_expired() from public;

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
                   'geekofio.agent_send_up(pg_catalog.int8)'::pg_catalog.regprocedure,
                   'geekofio.agent_lock_line(pg_catalog.int8[])'::pg_catalog.regprocedure,
                   'geekofio.model_await_retirements()'::pg_catalog.regprocedure,
                   'geekofio.agent_retirement_cascade()'::pg_catalog.regprocedure,
                   'geekofio.model_send_up()'::pg_catalog.regprocedure,
                   'geekofio.agent_retire_expired()'::pg_catalog.regprocedure
               ]::pg_catalog.oid[])
           and a.grantee operator(pg_catalog.<>) p.proowner
    loop
        execute pg_catalog.format('revoke all on %s from %s', target, grantee);
    end loop;
end
$$;

grant execute on function geekofio.agent_retire_expired() to geekofio_gateway;
grant insert (agent_id) on geekofio.agent_retirement to geekofio_steward;
