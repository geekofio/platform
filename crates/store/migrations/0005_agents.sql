-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- A row is never changed. A subordinate is proposed until `agent_activation` names it, a root
-- is active as made, and either is retired once `agent_retirement` names it.
create table geekofio.agent (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    uid pg_catalog.text not null,
    parent_id pg_catalog.int8
        constraint agent_parent_is_registered references geekofio.agent (id),
    orchestrator pg_catalog.bool not null default false,
    depth pg_catalog.int4 not null,
    created_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    expires_at pg_catalog.timestamptz not null,
    constraint agent_uid_once unique (uid),
    constraint agent_uid_length check (
        pg_catalog.char_length(uid) operator(pg_catalog.>) 0
        and pg_catalog.char_length(uid) operator(pg_catalog.<=) 256),
    -- A parent is older than its child, so the agents form a tree.
    constraint agent_parent_is_older check (parent_id operator(pg_catalog.<) id),
    -- A chain holds at most 8 agents, and the root is at depth 0.
    constraint agent_depth_bounded check (
        depth operator(pg_catalog.>=) 0 and depth operator(pg_catalog.<=) 7),
    constraint agent_only_a_root_is_at_depth_0 check (
        (parent_id is null) operator(pg_catalog.=) (depth operator(pg_catalog.=) 0)),
    constraint agent_orchestrator_is_a_root check (not orchestrator or parent_id is null),
    constraint agent_expires_at_finite check (pg_catalog.isfinite(expires_at)),
    constraint agent_expires_after_creation check (expires_at operator(pg_catalog.>) created_at)
);

create table geekofio.agent_activation (
    agent_id pg_catalog.int8
        constraint agent_activation_once primary key
        constraint agent_activation_of_an_agent references geekofio.agent (id),
    activated_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp()
);

create table geekofio.agent_retirement (
    agent_id pg_catalog.int8
        constraint agent_retirement_once primary key
        constraint agent_retirement_of_an_agent references geekofio.agent (id),
    retired_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp()
);

-- Every write to the registry holds one lock until it commits, so each check below sees every
-- earlier write. Only `read committed` takes a new snapshot after the wait.
create function geekofio.agent_serialise() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if (pg_catalog.current_setting('transaction_isolation')
            operator(pg_catalog.=) 'read committed') is not true then
        raise exception using
            errcode = 'feature_not_supported',
            message = 'the agent registry is written at read committed only';
    end if;
    perform pg_catalog.pg_advisory_xact_lock(
        pg_catalog.hashtextextended('geekofio.agent', 0));
    return null;
end
$$;

-- Invoker, so that `current_user` is the role that is inserting.
create function geekofio.agent_authorise() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    parent geekofio.agent;
    usable pg_catalog.bool;
begin
    if not pg_catalog.pg_has_role(
        case when new.parent_id is null
             then 'geekofio_steward' else 'geekofio_gateway' end::pg_catalog.name,
        'usage')
    then
        raise exception using
            errcode = 'insufficient_privilege',
            message = pg_catalog.format('role %I may not register this agent', current_user);
    end if;

    if new.parent_id is null then
        new.depth := 0;
        if new.orchestrator and exists (
            select from geekofio.agent a
             where a.orchestrator
               and a.expires_at operator(pg_catalog.>) pg_catalog.clock_timestamp()
               and not exists (
                   select from geekofio.agent_retirement r
                    where r.agent_id operator(pg_catalog.=) a.id))
        then
            raise exception using
                errcode = 'unique_violation',
                constraint = 'agent_one_orchestrator',
                message = 'there is already an orchestrator';
        end if;
        return new;
    end if;

    -- The parent and all above it are active, unexpired and not retired.
    with recursive line as (
        select a.id, a.parent_id, a.expires_at
          from geekofio.agent a where a.id operator(pg_catalog.=) new.parent_id
        union all
        select a.id, a.parent_id, a.expires_at
          from line l
          join geekofio.agent a
            on a.id operator(pg_catalog.=) l.parent_id and a.id operator(pg_catalog.<) l.id
    )
    select pg_catalog.bool_or(l.parent_id is null) and pg_catalog.bool_and(
               l.expires_at operator(pg_catalog.>) pg_catalog.clock_timestamp()
               and (l.parent_id is null or exists (
                   select from geekofio.agent_activation v
                    where v.agent_id operator(pg_catalog.=) l.id))
               and not exists (
                   select from geekofio.agent_retirement r
                    where r.agent_id operator(pg_catalog.=) l.id))
      into usable
      from line l;
    -- A missing parent leaves this null, which refuses.
    if usable is not true then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_parent_is_active',
            message = 'the parent is not an active agent';
    end if;

    select * into parent from geekofio.agent a where a.id operator(pg_catalog.=) new.parent_id;
    if (new.expires_at operator(pg_catalog.<=) parent.expires_at) is not true then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_expires_within_parent',
            message = 'an agent cannot outlive its parent';
    end if;
    new.depth := parent.depth operator(pg_catalog.+) 1;
    return new;
end
$$;

create function geekofio.agent_activation_allowed() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    usable pg_catalog.bool;
begin
    with recursive line as (
        select a.id, a.parent_id, a.expires_at
          from geekofio.agent a
         where a.id operator(pg_catalog.=) new.agent_id and a.parent_id is not null
        union all
        select a.id, a.parent_id, a.expires_at
          from line l
          join geekofio.agent a
            on a.id operator(pg_catalog.=) l.parent_id and a.id operator(pg_catalog.<) l.id
    )
    select pg_catalog.bool_or(l.parent_id is null) and pg_catalog.bool_and(
               l.expires_at operator(pg_catalog.>) pg_catalog.clock_timestamp()
               and (l.parent_id is null or l.id operator(pg_catalog.=) new.agent_id or exists (
                   select from geekofio.agent_activation v
                    where v.agent_id operator(pg_catalog.=) l.id))
               and not exists (
                   select from geekofio.agent_retirement r
                    where r.agent_id operator(pg_catalog.=) l.id))
      into usable
      from line l;
    if usable is not true then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_activation_of_a_proposal',
            message = 'no proposed subordinate to activate';
    end if;
    return new;
end
$$;

-- A replica session skips foreign keys, and a row for an id not yet used would wait for it.
create function geekofio.agent_retirement_allowed() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if not exists (
        select from geekofio.agent a where a.id operator(pg_catalog.=) new.agent_id)
    then
        raise exception using
            errcode = 'foreign_key_violation',
            constraint = 'agent_retirement_of_an_agent',
            message = 'no such agent to retire';
    end if;
    return new;
end
$$;

create function geekofio.agent_is_final() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    raise exception using
        errcode = 'restrict_violation',
        message = pg_catalog.format('rows of %I cannot be changed or removed', tg_table_name);
end
$$;

-- An agent's account sits under its registered parent's account, and a root's under none.
create function geekofio.agent_ledger_account() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if new.kind operator(pg_catalog.=) 'agent' and not exists (
        select from geekofio.agent a
         where a.uid operator(pg_catalog.=) new.agent_uid
           and case when a.parent_id is null then new.parent_id is null
                    else exists (
                        select from geekofio.agent p
                          join geekofio.ledger_account l
                            on l.agent_uid operator(pg_catalog.=) p.uid
                         where p.id operator(pg_catalog.=) a.parent_id
                           and l.id operator(pg_catalog.=) new.parent_id)
               end)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'ledger_account_follows_the_registry',
            message = 'an agent account must follow the agent registry';
    end if;
    return null;
end
$$;

-- The statement trigger takes the lock before any row trigger reads.
create trigger agent_serialise before insert on geekofio.agent
    for each statement execute function geekofio.agent_serialise();
create trigger agent_serialise before insert on geekofio.agent_activation
    for each statement execute function geekofio.agent_serialise();
create trigger agent_serialise before insert on geekofio.agent_retirement
    for each statement execute function geekofio.agent_serialise();
create trigger agent_authorise before insert on geekofio.agent
    for each row execute function geekofio.agent_authorise();
create trigger agent_activation_allowed before insert on geekofio.agent_activation
    for each row execute function geekofio.agent_activation_allowed();
create trigger agent_retirement_allowed before insert on geekofio.agent_retirement
    for each row execute function geekofio.agent_retirement_allowed();
create trigger agent_is_final before update or delete or truncate on geekofio.agent
    for each statement execute function geekofio.agent_is_final();
create trigger agent_is_final before update or delete or truncate on geekofio.agent_activation
    for each statement execute function geekofio.agent_is_final();
create trigger agent_is_final before update or delete or truncate on geekofio.agent_retirement
    for each statement execute function geekofio.agent_is_final();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.agent enable always trigger agent_serialise;
alter table geekofio.agent_activation enable always trigger agent_serialise;
alter table geekofio.agent_retirement enable always trigger agent_serialise;
alter table geekofio.agent enable always trigger agent_authorise;
alter table geekofio.agent_activation enable always trigger agent_activation_allowed;
alter table geekofio.agent_retirement enable always trigger agent_retirement_allowed;
alter table geekofio.agent enable always trigger agent_is_final;
alter table geekofio.agent_activation enable always trigger agent_is_final;
alter table geekofio.agent_retirement enable always trigger agent_is_final;

-- The foreign key keeps a registered agent from being removed under its account. It does not
-- compare parents, and a replica session skips it, so the trigger checks both.
-- The registry starts empty, so an agent account opened before it cannot be registered.
do $$
begin
    if exists (
        select from geekofio.ledger_account a where a.kind operator(pg_catalog.=) 'agent')
    then
        raise exception using
            errcode = 'object_not_in_prerequisite_state',
            message = '0005 needs geekofio.ledger_account to hold no agent accounts';
    end if;
end
$$;
alter table geekofio.ledger_account
    add constraint ledger_account_agent_is_registered
    foreign key (agent_uid) references geekofio.agent (uid);
create trigger agent_ledger_account after insert on geekofio.ledger_account
    for each row execute function geekofio.agent_ledger_account();
alter table geekofio.ledger_account enable always trigger agent_ledger_account;
-- Changing or removing an account would move those under it. `balance` alone may change.
create trigger agent_ledger_account_is_final
    before update of id, kind, agent_uid, parent_id or delete or truncate
    on geekofio.ledger_account
    for each statement execute function geekofio.agent_is_final();
alter table geekofio.ledger_account enable always trigger agent_ledger_account_is_final;

revoke all on function geekofio.agent_serialise() from public;
revoke all on function geekofio.agent_authorise() from public;
revoke all on function geekofio.agent_activation_allowed() from public;
revoke all on function geekofio.agent_retirement_allowed() from public;
revoke all on function geekofio.agent_is_final() from public;
revoke all on function geekofio.agent_ledger_account() from public;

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
                         'geekofio.agent'::pg_catalog.regclass,
                         'geekofio.agent_id_seq'::pg_catalog.regclass,
                         'geekofio.agent_activation'::pg_catalog.regclass,
                         'geekofio.agent_retirement'::pg_catalog.regclass
                     ]::pg_catalog.oid[])
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=) any (array[
                         'geekofio.agent_serialise()'::pg_catalog.regprocedure,
                         'geekofio.agent_authorise()'::pg_catalog.regprocedure,
                         'geekofio.agent_activation_allowed()'::pg_catalog.regprocedure,
                         'geekofio.agent_retirement_allowed()'::pg_catalog.regprocedure,
                         'geekofio.agent_is_final()'::pg_catalog.regprocedure,
                         'geekofio.agent_ledger_account()'::pg_catalog.regprocedure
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

grant select on geekofio.agent, geekofio.agent_activation, geekofio.agent_retirement
    to geekofio_gateway, geekofio_steward;
-- Only the steward can name an orchestrator, and only the gateway a parent.
grant insert (uid, orchestrator, expires_at) on geekofio.agent to geekofio_steward;
grant insert (uid, parent_id, expires_at) on geekofio.agent to geekofio_gateway;
grant insert (agent_id) on geekofio.agent_activation to geekofio_gateway;
grant insert (agent_id) on geekofio.agent_retirement to geekofio_gateway;
