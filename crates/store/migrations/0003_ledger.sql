-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- `funding` is where money comes from, `cost` and `simulated_pay` are where it ends.
create table geekofio.ledger_account (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    kind pg_catalog.text not null default 'agent',
    agent_uid pg_catalog.text,
    parent_id pg_catalog.int8,
    parent_kind pg_catalog.text generated always as
        (case when parent_id is not null then 'agent'::pg_catalog.text end) stored,
    balance pg_catalog.int8 not null default 0,
    simulated pg_catalog.bool not null default true,
    constraint ledger_account_kind check (kind operator(pg_catalog.=) any
        (array['funding', 'agent', 'cost', 'simulated_pay']::pg_catalog.text[])),
    constraint ledger_account_agent_uid check (
        (kind operator(pg_catalog.=) 'agent') operator(pg_catalog.=) (agent_uid is not null)
        and (agent_uid is null or agent_uid operator(pg_catalog.<>) '')),
    constraint ledger_account_only_agents_have_parents
        check (parent_id is null or kind operator(pg_catalog.=) 'agent'),
    -- A parent is older than its child, so the accounts form a tree.
    constraint ledger_account_parent_is_older check (parent_id operator(pg_catalog.<) id),
    constraint ledger_account_balance_not_negative
        check (kind operator(pg_catalog.=) 'funding' or balance operator(pg_catalog.>=) 0),
    constraint ledger_account_simulated check (simulated),
    constraint ledger_account_one_per_agent unique (agent_uid),
    constraint ledger_account_id_kind unique (id, kind),
    constraint ledger_account_parent_is_an_agent foreign key (parent_id, parent_kind)
        references geekofio.ledger_account (id, kind)
);

create unique index ledger_account_one_per_system_kind
    on geekofio.ledger_account (kind) where kind operator(pg_catalog.<>) 'agent';

insert into geekofio.ledger_account (kind) values ('funding'), ('cost'), ('simulated_pay');

-- One row moves one amount from one account to another, so it cannot be unbalanced.
create table geekofio.ledger_transaction (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    kind pg_catalog.text not null,
    from_account_id pg_catalog.int8 not null references geekofio.ledger_account (id),
    to_account_id pg_catalog.int8 not null references geekofio.ledger_account (id),
    amount_cents pg_catalog.int8 not null,
    memo pg_catalog.text not null,
    recorded_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    simulated pg_catalog.bool not null default true,
    constraint ledger_transaction_kind check (kind operator(pg_catalog.=) any
        (array['fund', 'delegate', 'return', 'cost', 'simulated_pay']::pg_catalog.text[])),
    constraint ledger_transaction_two_accounts
        check (from_account_id operator(pg_catalog.<>) to_account_id),
    constraint ledger_transaction_amount_positive check (amount_cents operator(pg_catalog.>) 0),
    constraint ledger_transaction_memo_short
        check (pg_catalog.char_length(memo) operator(pg_catalog.<=) 200),
    constraint ledger_transaction_recorded_at_finite
        check (pg_catalog.isfinite(recorded_at)),
    constraint ledger_transaction_simulated check (simulated)
);

-- Invoker, so that `current_user` is the role that is inserting.
create function geekofio.ledger_authorise() returns trigger
    language plpgsql security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    source geekofio.ledger_account;
    target geekofio.ledger_account;
    routed pg_catalog.bool;
begin
    if not pg_catalog.pg_has_role(
        case when new.kind operator(pg_catalog.=) 'fund'
             then 'geekofio_steward' else 'geekofio_gateway' end::pg_catalog.name,
        'usage')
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
            target.kind operator(pg_catalog.=) 'agent'
            and source.parent_id operator(pg_catalog.=) target.id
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

-- Definer, because no role may write a balance. Each update locks its row and applies to the
-- latest version of it, so the balance check holds between concurrent transactions.
create function geekofio.ledger_apply() returns trigger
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
       set balance = a.balance operator(pg_catalog.-) new.amount_cents
     where a.id operator(pg_catalog.=) new.from_account_id;
    update geekofio.ledger_account a
       set balance = a.balance operator(pg_catalog.+) new.amount_cents
     where a.id operator(pg_catalog.=) new.to_account_id;
    return null;
end
$$;

create trigger ledger_authorise before insert on geekofio.ledger_transaction
    for each row execute function geekofio.ledger_authorise();
create trigger ledger_apply after insert on geekofio.ledger_transaction
    for each row execute function geekofio.ledger_apply();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.ledger_transaction enable always trigger ledger_authorise;
alter table geekofio.ledger_transaction enable always trigger ledger_apply;

-- A role that could execute `ledger_apply` could attach it to a table of its own and write
-- any balance. PUBLIC holds execute by default, and default privileges can add more.
revoke all on function geekofio.ledger_authorise() from public;
revoke all on function geekofio.ledger_apply() from public;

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
                         'geekofio.ledger_account'::pg_catalog.regclass,
                         'geekofio.ledger_account_id_seq'::pg_catalog.regclass,
                         'geekofio.ledger_transaction'::pg_catalog.regclass,
                         'geekofio.ledger_transaction_id_seq'::pg_catalog.regclass
                     ]::pg_catalog.oid[])
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=) any (array[
                         'geekofio.ledger_authorise()'::pg_catalog.regprocedure,
                         'geekofio.ledger_apply()'::pg_catalog.regprocedure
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

grant select on geekofio.ledger_account, geekofio.ledger_transaction
    to geekofio_gateway, geekofio_steward;
grant insert (agent_uid, parent_id) on geekofio.ledger_account to geekofio_gateway;
grant insert (kind, from_account_id, to_account_id, amount_cents, memo)
    on geekofio.ledger_transaction to geekofio_gateway, geekofio_steward;
