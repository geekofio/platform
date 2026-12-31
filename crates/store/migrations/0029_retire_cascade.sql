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
    return new;
end
$$;

-- While an agent is retired, what it has free goes to the account above it, and a top-level
-- agent's to the funding source it came from. The caller holds the accounts' locks.
create function geekofio.agent_send_up(sender pg_catalog.int8) returns pg_catalog.void
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    climbing pg_catalog.int8 := sender;
    account geekofio.ledger_account;
    free pg_catalog.int8;
begin
    while exists (
        select from geekofio.agent_retirement r
         where r.agent_id operator(pg_catalog.=) climbing)
    loop
        select l.* into account
          from geekofio.agent g
          join geekofio.ledger_account l on l.agent_uid operator(pg_catalog.=) g.uid
         where g.id operator(pg_catalog.=) climbing;
        free := geekofio.ledger_hold_return(account.agent_uid);
        -- An account that overran holds nothing to give back.
        if free operator(pg_catalog.>) 0 then
            insert into geekofio.ledger_transaction
                (kind, from_account_id, to_account_id, amount_micros, memo)
            select 'return', account.id, t.id, free, 'returned at retirement'
              from geekofio.ledger_account t
             where case when account.parent_id is null
                        then t.kind operator(pg_catalog.=) 'funding'
                        else t.id operator(pg_catalog.=) account.parent_id end;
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
            message = 'a reservation is settled or closed at read committed only';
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

-- What a settlement or a close frees in a retired agent's account goes on up, to the nearest
-- agent that is not retired.
create function geekofio.model_settlement_return() returns pg_catalog.trigger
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

-- As in 0003, with two additions for the owner, as which the functions above insert: it may
-- record a `return`, and only it may send a retired top-level agent's money to the funding
-- source.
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
        and not (new.kind operator(pg_catalog.=) 'return' and owned)
    then
        raise exception using
            errcode = 'insufficient_privilege',
            message = pg_catalog.format('role %I may not record %L', current_user, new.kind);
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

create trigger agent_retirement_cascade after insert on geekofio.agent_retirement
    referencing new table as retired
    for each statement execute function geekofio.agent_retirement_cascade();
-- Triggers fire in name order: the first two come ahead of `model_close_allowed` and
-- `model_settlement_allowed`, and the last follows `model_settlement_charge`.
create trigger model_close_after_retirements before insert on geekofio.model_close
    for each row execute function geekofio.model_await_retirements();
create trigger model_settlement_after_retirements before insert on geekofio.model_settlement
    for each row execute function geekofio.model_await_retirements();
create trigger model_settlement_return after insert on geekofio.model_settlement
    for each row execute function geekofio.model_settlement_return();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.agent_retirement enable always trigger agent_retirement_cascade;
alter table geekofio.model_settlement enable always trigger model_settlement_return;
alter table geekofio.model_settlement enable always trigger model_settlement_after_retirements;
alter table geekofio.model_close enable always trigger model_close_after_retirements;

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
revoke all on function geekofio.model_settlement_return() from public;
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
                   'geekofio.model_settlement_return()'::pg_catalog.regprocedure,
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
