-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- Charter 2.11: a kind of agent is a name and the list of actions an agent of that kind may
-- take. A person approves each kind once.

-- An agent registered before kinds were could only be given one that nobody approved.
do $$
begin
    if exists (select from geekofio.agent) then
        raise exception using
            errcode = 'object_not_in_prerequisite_state',
            message = '0027_kinds requires an empty geekofio.agent';
    end if;
end
$$;

create table geekofio.agent_kind (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    name pg_catalog.text not null
        constraint agent_kind_name_once unique
        constraint agent_kind_name_plain
            check (name operator(pg_catalog.~) '^[A-Za-z0-9._-]{1,64}$'),
    -- The transaction that made the kind, the only one that may list its actions.
    made_in pg_catalog.xid8 not null
);

create table geekofio.agent_kind_action (
    kind_id pg_catalog.int8 not null
        constraint agent_kind_action_of_a_kind references geekofio.agent_kind (id),
    action pg_catalog.text not null
        constraint agent_kind_action_plain
            check (action operator(pg_catalog.~) '^[A-Za-z]{1,64}$'),
    constraint agent_kind_action_once primary key (kind_id, action)
);

-- With no request, a person approved the kind by making a top-level agent of it.
--
-- A kind is created once a top-level agent is of it, or an activated one. Until then a stop
-- after the approval ends it (charter 3.6), and a person may approve the kind again.
create table geekofio.agent_kind_approval (
    kind_id pg_catalog.int8 not null
        constraint agent_kind_approval_of_a_kind references geekofio.agent_kind (id),
    request_id pg_catalog.int8
        constraint agent_kind_approval_of_a_request
            references geekofio.approval_request (id),
    -- The latest stop there had been at the approval, or 0.
    after_stop_id pg_catalog.int8 not null,
    approved_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    constraint agent_kind_approval_once primary key (kind_id, after_stop_id)
);

-- A person's retirement of a kind. Nothing is created under it again.
create table geekofio.agent_kind_retirement (
    kind_id pg_catalog.int8
        constraint agent_kind_retirement_once primary key
        constraint agent_kind_retirement_of_a_kind references geekofio.agent_kind (id),
    retired_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp()
);

alter table geekofio.agent
    add column kind_id pg_catalog.int8 not null
        constraint agent_kind_is_registered references geekofio.agent_kind (id);

-- The transaction that activated the agent, savepoints and all. No role is granted the
-- column, so the database fills it, and no row is updated.
alter table geekofio.agent_activation
    add column made_in pg_catalog.xid8 not null default pg_catalog.pg_current_xact_id();

create function geekofio.agent_kind_made() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    new.made_in := pg_catalog.pg_current_xact_id();
    return new;
end
$$;

-- A kind's list is fixed when the kind is made. A restored database counts its transactions
-- afresh and can reach `made_in` again, so a kind in use or approved takes nothing either.
create function geekofio.agent_kind_action_allowed() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if not exists (
        select from geekofio.agent_kind k
         where k.id operator(pg_catalog.=) new.kind_id
           and k.made_in operator(pg_catalog.=) pg_catalog.pg_current_xact_id())
        or exists (
            select from geekofio.agent_kind_approval p
             where p.kind_id operator(pg_catalog.=) new.kind_id)
        or exists (
            select from geekofio.agent a
             where a.kind_id operator(pg_catalog.=) new.kind_id)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_kind_action_with_its_kind',
            message = 'a kind''s list cannot change: a different list is a new kind';
    end if;
    return new;
end
$$;

create function geekofio.agent_kind_listed() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if not exists (
        select from geekofio.agent_kind_action a where a.kind_id operator(pg_catalog.=) new.id)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_kind_has_an_action',
            message = 'a kind lists at least one action';
    end if;
    return null;
end
$$;

-- With no request, only the steward approves, and only the kind of a top-level agent. With
-- one, the request must be an approved create that names this kind and the hash of its list:
-- SHA-256, in hex, of the actions in byte order with a comma between. Its context must be
-- flat and name one kind, so that the steward is shown all that it says of kinds.
create function geekofio.agent_kind_approval_allowed() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    named pg_catalog.text;
    listed pg_catalog.text;
begin
    select coalesce(pg_catalog.max(s.id), 0) into new.after_stop_id from geekofio.steward_stop s;

    -- Nothing can come of approving a retired kind, so it is not approved.
    if exists (
        select from geekofio.agent_kind_retirement t
         where t.kind_id operator(pg_catalog.=) new.kind_id)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_kind_not_retired',
            message = 'the kind is retired';
    end if;

    if new.request_id is null then
        if not pg_catalog.pg_has_role('geekofio_steward'::pg_catalog.name, 'usage')
            or not exists (
                select from geekofio.agent a
                 where a.kind_id operator(pg_catalog.=) new.kind_id and a.parent_id is null)
        then
            raise exception using
                errcode = 'check_violation',
                constraint = 'agent_kind_approval_by_a_person',
                message = 'with no request, the steward approves the kind of a top-level agent';
        end if;
        return new;
    end if;

    select k.name,
           pg_catalog.encode(pg_catalog.sha256(pg_catalog.convert_to(
               (select pg_catalog.string_agg(
                           a.action, ',' order by a.action collate pg_catalog."C")
                  from geekofio.agent_kind_action a
                 where a.kind_id operator(pg_catalog.=) k.id),
               'UTF8')), 'hex')
      into named, listed
      from geekofio.agent_kind k
     where k.id operator(pg_catalog.=) new.kind_id;

    -- The context is a list of `[name, tag, payload]` nodes, its own record first. Any other
    -- record or set is nested in it.
    if not exists (
        select from geekofio.approval_request r
          join geekofio.approval_decision d on d.request_id operator(pg_catalog.=) r.id
         cross join lateral (
             select pg_catalog.count(*) filter (where
                        n.place operator(pg_catalog.>) 1
                        and (n.node operator(pg_catalog.->>) 1)
                            operator(pg_catalog.=) any (array['record', 'set']))
                        as nested,
                    pg_catalog.count(*) filter (where
                        (n.node operator(pg_catalog.->>) 0) operator(pg_catalog.=) 'kindName')
                        as names,
                    pg_catalog.count(*) filter (where
                        (n.node operator(pg_catalog.->>) 0) operator(pg_catalog.=) 'kindName'
                        and (n.node operator(pg_catalog.->>) 1) operator(pg_catalog.=) 'string'
                        and (n.node operator(pg_catalog.->>) 2) operator(pg_catalog.=) named)
                        as of_this_name,
                    pg_catalog.count(*) filter (where
                        (n.node operator(pg_catalog.->>) 0)
                            operator(pg_catalog.=) 'kindActionsHash')
                        as hashes,
                    pg_catalog.count(*) filter (where
                        (n.node operator(pg_catalog.->>) 0)
                            operator(pg_catalog.=) 'kindActionsHash'
                        and (n.node operator(pg_catalog.->>) 1) operator(pg_catalog.=) 'string'
                        and (n.node operator(pg_catalog.->>) 2) operator(pg_catalog.=) listed)
                        as of_this_list
               from pg_catalog.json_array_elements(r.context)
                        with ordinality as n (node, place)) as c
         where r.id operator(pg_catalog.=) new.request_id
           and d.approved
           and r.action operator(pg_catalog.=) 'Geekofio::Action::"createSubordinate"'
           and c.nested operator(pg_catalog.=) 0
           and c.names operator(pg_catalog.=) 1
           and c.of_this_name operator(pg_catalog.=) 1
           and c.hashes operator(pg_catalog.=) 1
           and c.of_this_list operator(pg_catalog.=) 1)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_kind_approval_of_the_list_shown',
            message = 'no approved request shows this kind and its list';
    end if;
    return new;
end
$$;

-- A person's approval of a create approves the kind it shows, in the same transaction. Definer,
-- because no role may write an approval of a kind that names a request.
create function geekofio.approval_decision_approves_kind() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
begin
    insert into geekofio.agent_kind_approval (kind_id, request_id)
    select k.id, r.id
      from geekofio.approval_request r
     cross join lateral pg_catalog.json_array_elements(r.context) as n (node)
      join geekofio.agent_kind k
        on k.name operator(pg_catalog.=) (n.node operator(pg_catalog.->>) 2)
     where r.id operator(pg_catalog.=) new.request_id
       and r.action operator(pg_catalog.=) 'Geekofio::Action::"createSubordinate"'
       and (n.node operator(pg_catalog.->>) 0) operator(pg_catalog.=) 'kindName'
    on conflict (kind_id, after_stop_id) do nothing;
    return null;
end
$$;

-- The next two keep the gateway's rules against a gateway that writes the registry itself.
create function geekofio.agent_kind_within_parent() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    -- A null kind is left to the column's own rule.
    if new.parent_id is not null and new.kind_id is not null and (
        not exists (
            select from geekofio.agent_kind_action c
             where c.kind_id operator(pg_catalog.=) new.kind_id)
        or exists (
            select from geekofio.agent_kind_action c
             where c.kind_id operator(pg_catalog.=) new.kind_id
               and not exists (
                   select from geekofio.agent p
                     join geekofio.agent_kind_action a
                       on a.kind_id operator(pg_catalog.=) p.kind_id
                    where p.id operator(pg_catalog.=) new.parent_id
                      and a.action operator(pg_catalog.=) c.action)))
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_kind_within_parent',
            message = 'a subordinate''s kind lists only what its parent''s does';
    end if;
    return new;
end
$$;

-- The kind's approval stands at this activation: no stop has come since it, or an agent was
-- already created under the kind. Runs before the insert and again at commit. No activation
-- of the running transaction counts, or two of them would each keep the other.
create function geekofio.agent_kind_approved() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if not exists (
        select from geekofio.agent a
          join geekofio.agent_kind_approval p on p.kind_id operator(pg_catalog.=) a.kind_id
         where a.id operator(pg_catalog.=) new.agent_id
           and (not exists (
                    select from geekofio.steward_stop s
                     where s.id operator(pg_catalog.>) p.after_stop_id)
                or exists (
                    select from geekofio.agent o
                     where o.kind_id operator(pg_catalog.=) a.kind_id
                       and (o.parent_id is null or exists (
                           select from geekofio.agent_activation v
                            where v.agent_id operator(pg_catalog.=) o.id
                              and v.made_in operator(pg_catalog.<>)
                                  pg_catalog.pg_current_xact_id())))))
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_activation_of_an_approved_kind',
            message = 'nobody''s approval of the agent''s kind stands';
    end if;
    return new;
end
$$;

-- Nothing is registered or started under a retired kind.
create function geekofio.agent_kind_in_use() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    retired pg_catalog.bool;
begin
    if tg_table_name operator(pg_catalog.=) 'agent' then
        select exists (
            select from geekofio.agent_kind_retirement r
             where r.kind_id operator(pg_catalog.=) new.kind_id) into retired;
    else
        select exists (
            select from geekofio.agent a
              join geekofio.agent_kind_retirement r
                on r.kind_id operator(pg_catalog.=) a.kind_id
             where a.id operator(pg_catalog.=) new.agent_id) into retired;
    end if;
    if retired then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_kind_not_retired',
            message = 'the kind is retired';
    end if;
    return new;
end
$$;

-- An agent is active when it has been activated, or is top-level, and neither it nor any
-- above it is retired or expired. The registry's lock is held, so none is being created.
create function geekofio.agent_kind_retirement_allowed() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if (current_user operator(pg_catalog.=) 'geekofio_steward') is not true then
        raise exception using
            errcode = 'insufficient_privilege',
            constraint = 'agent_kind_retirement_by_the_steward',
            message = 'only the steward retires a kind';
    end if;
    if exists (
        with recursive line as (
            select a.id as of_kind, a.id, a.parent_id, a.expires_at
              from geekofio.agent a
             where a.kind_id operator(pg_catalog.=) new.kind_id
               and (a.parent_id is null or exists (
                   select from geekofio.agent_activation v
                    where v.agent_id operator(pg_catalog.=) a.id))
            union all
            select l.of_kind, a.id, a.parent_id, a.expires_at
              from line l
              join geekofio.agent a
                on a.id operator(pg_catalog.=) l.parent_id and a.id operator(pg_catalog.<) l.id
        )
        select from line l
         group by l.of_kind
        having pg_catalog.bool_and(
            l.expires_at operator(pg_catalog.>) pg_catalog.clock_timestamp()
            and not exists (
                select from geekofio.agent_retirement r
                 where r.agent_id operator(pg_catalog.=) l.id)))
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'agent_kind_retirement_of_an_unused_kind',
            message = 'an active agent has the kind';
    end if;
    new.retired_at := pg_catalog.clock_timestamp();
    return new;
end
$$;

create trigger agent_kind_within_parent before insert on geekofio.agent
    for each row execute function geekofio.agent_kind_within_parent();
create trigger agent_kind_in_use before insert on geekofio.agent
    for each row execute function geekofio.agent_kind_in_use();
create trigger agent_kind_in_use before insert on geekofio.agent_activation
    for each row execute function geekofio.agent_kind_in_use();
-- An activation waits for a stop in flight, as an approval does, so that it sees it. Triggers
-- of one kind fire in the order of their names, so each wait comes before its check.
create trigger agent_kind_approval_awaits_stop before insert on geekofio.agent_activation
    for each row execute function geekofio.approval_awaits_stop();
create trigger agent_kind_approved before insert on geekofio.agent_activation
    for each row execute function geekofio.agent_kind_approved();
create constraint trigger agent_kind_commit_awaits_stop after insert
    on geekofio.agent_activation deferrable initially deferred
    for each row execute function geekofio.approval_awaits_stop();
create constraint trigger agent_kind_still_approved after insert
    on geekofio.agent_activation deferrable initially deferred
    for each row execute function geekofio.agent_kind_approved();
-- The registry's lock puts a retirement before or after each creation, never during one.
create trigger agent_serialise before insert on geekofio.agent_kind_retirement
    for each statement execute function geekofio.agent_serialise();
create trigger agent_kind_retirement_allowed before insert on geekofio.agent_kind_retirement
    for each row execute function geekofio.agent_kind_retirement_allowed();
create trigger agent_kind_made before insert on geekofio.agent_kind
    for each row execute function geekofio.agent_kind_made();
create constraint trigger agent_kind_listed after insert on geekofio.agent_kind
    deferrable initially deferred
    for each row execute function geekofio.agent_kind_listed();
create trigger agent_kind_action_allowed before insert on geekofio.agent_kind_action
    for each row execute function geekofio.agent_kind_action_allowed();
create trigger agent_kind_approval_allowed before insert on geekofio.agent_kind_approval
    for each row execute function geekofio.agent_kind_approval_allowed();
create trigger approval_decision_approves_kind after insert on geekofio.approval_decision
    for each row when (new.approved)
    execute function geekofio.approval_decision_approves_kind();
create trigger agent_kind_is_final before update or delete or truncate on geekofio.agent_kind
    for each statement execute function geekofio.agent_is_final();
create trigger agent_kind_is_final
    before update or delete or truncate on geekofio.agent_kind_action
    for each statement execute function geekofio.agent_is_final();
create trigger agent_kind_is_final
    before update or delete or truncate on geekofio.agent_kind_approval
    for each statement execute function geekofio.agent_is_final();
create trigger agent_kind_is_final
    before update or delete or truncate on geekofio.agent_kind_retirement
    for each statement execute function geekofio.agent_is_final();

-- The log holds one entry for each retirement. Only a person's act has an empty chain and is
-- allowed, so a request refused under the same name takes its place in neither.
create unique index audit_entry_one_kind_retirement on geekofio.audit_entry (resource)
    where action operator(pg_catalog.=) 'Geekofio::Action::"retireKind"'
      and outcome operator(pg_catalog.=) 'allow'
      and pg_catalog.cardinality(chain) operator(pg_catalog.=) 0;

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.agent enable always trigger agent_kind_within_parent;
alter table geekofio.agent enable always trigger agent_kind_in_use;
alter table geekofio.agent_activation enable always trigger agent_kind_in_use;
alter table geekofio.agent_activation enable always trigger agent_kind_approval_awaits_stop;
alter table geekofio.agent_activation enable always trigger agent_kind_approved;
alter table geekofio.agent_activation enable always trigger agent_kind_commit_awaits_stop;
alter table geekofio.agent_activation enable always trigger agent_kind_still_approved;
alter table geekofio.agent_kind_retirement enable always trigger agent_serialise;
alter table geekofio.agent_kind_retirement enable always trigger agent_kind_retirement_allowed;
alter table geekofio.agent_kind_retirement enable always trigger agent_kind_is_final;
alter table geekofio.agent_kind enable always trigger agent_kind_made;
alter table geekofio.agent_kind enable always trigger agent_kind_listed;
alter table geekofio.agent_kind_action enable always trigger agent_kind_action_allowed;
alter table geekofio.agent_kind_approval enable always trigger agent_kind_approval_allowed;
alter table geekofio.approval_decision enable always trigger approval_decision_approves_kind;
alter table geekofio.agent_kind enable always trigger agent_kind_is_final;
alter table geekofio.agent_kind_action enable always trigger agent_kind_is_final;
alter table geekofio.agent_kind_approval enable always trigger agent_kind_is_final;

revoke all on function geekofio.agent_kind_within_parent() from public;
revoke all on function geekofio.agent_kind_approved() from public;
revoke all on function geekofio.agent_kind_in_use() from public;
revoke all on function geekofio.agent_kind_retirement_allowed() from public;
revoke all on function geekofio.agent_kind_made() from public;
revoke all on function geekofio.agent_kind_action_allowed() from public;
revoke all on function geekofio.agent_kind_listed() from public;
revoke all on function geekofio.agent_kind_approval_allowed() from public;
revoke all on function geekofio.approval_decision_approves_kind() from public;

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
                         'geekofio.agent_kind'::pg_catalog.regclass,
                         'geekofio.agent_kind_id_seq'::pg_catalog.regclass,
                         'geekofio.agent_kind_action'::pg_catalog.regclass,
                         'geekofio.agent_kind_approval'::pg_catalog.regclass,
                         'geekofio.agent_kind_retirement'::pg_catalog.regclass
                     ]::pg_catalog.oid[])
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=) any (array[
                         'geekofio.agent_kind_within_parent()'::pg_catalog.regprocedure,
                         'geekofio.agent_kind_approved()'::pg_catalog.regprocedure,
                         'geekofio.agent_kind_in_use()'::pg_catalog.regprocedure,
                         'geekofio.agent_kind_retirement_allowed()'::pg_catalog.regprocedure,
                         'geekofio.agent_kind_made()'::pg_catalog.regprocedure,
                         'geekofio.agent_kind_action_allowed()'::pg_catalog.regprocedure,
                         'geekofio.agent_kind_listed()'::pg_catalog.regprocedure,
                         'geekofio.agent_kind_approval_allowed()'::pg_catalog.regprocedure,
                         'geekofio.approval_decision_approves_kind()'::pg_catalog.regprocedure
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

grant select on geekofio.agent_kind, geekofio.agent_kind_action, geekofio.agent_kind_approval,
        geekofio.agent_kind_retirement
    to geekofio_gateway, geekofio_steward;
grant insert (kind_id) on geekofio.agent_kind_retirement to geekofio_steward;
grant insert (name) on geekofio.agent_kind to geekofio_gateway, geekofio_steward;
grant insert (kind_id, action) on geekofio.agent_kind_action
    to geekofio_gateway, geekofio_steward;
grant insert (kind_id) on geekofio.agent_kind_approval to geekofio_steward;
grant insert (kind_id) on geekofio.agent to geekofio_gateway, geekofio_steward;
