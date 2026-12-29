-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- A caller names each write with a key of its own, so that a retry is known for what it is.
-- A caller is an agent's uid, or `steward`.
create table geekofio.action (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    caller pg_catalog.text not null,
    key pg_catalog.text not null,
    request_digest pg_catalog.bytea not null,
    begun_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    constraint action_key_once unique (caller, key),
    constraint action_caller_length check (
        pg_catalog.char_length(caller) operator(pg_catalog.>) 0
        and pg_catalog.char_length(caller) operator(pg_catalog.<=) 256),
    constraint action_key_form check (key operator(pg_catalog.~) '^[A-Za-z0-9._:-]{1,128}$'),
    constraint action_request_digest_length
        check (pg_catalog.octet_length(request_digest) operator(pg_catalog.=) 32)
);

-- An action waits for the steward's answer to this request.
create table geekofio.action_held (
    action_id pg_catalog.int8
        constraint action_held_once primary key references geekofio.action (id),
    request_id pg_catalog.int8 not null
        constraint action_held_request_once unique
        references geekofio.approval_request (id)
);

-- An action was logged as allowed before its effect, which leaves the database.
create table geekofio.action_allowed (
    action_id pg_catalog.int8
        constraint action_allowed_once primary key references geekofio.action (id),
    audit_sequence pg_catalog.int8 not null,
    constraint action_allowed_sequence_not_negative
        check (audit_sequence operator(pg_catalog.>=) 0)
);

-- How an action ended, the entry that says so, and what a retry is answered with.
create table geekofio.action_end (
    action_id pg_catalog.int8
        constraint action_end_once primary key references geekofio.action (id),
    outcome pg_catalog.text not null,
    audit_sequence pg_catalog.int8 not null,
    result pg_catalog.json,
    constraint action_end_sequence_not_negative
        check (audit_sequence operator(pg_catalog.>=) 0),
    constraint action_end_outcome_known check (outcome operator(pg_catalog.=) any
        (array['refused', 'done', 'failed']::pg_catalog.text[]))
);

-- One action moves money out of an account once.
alter table geekofio.ledger_transaction
    add column action_id pg_catalog.int8
        constraint ledger_transaction_of_an_action references geekofio.action (id);

create unique index ledger_transaction_action_once
    on geekofio.ledger_transaction (action_id, from_account_id) where action_id is not null;

-- Invoker, so that `current_user` is the role that is inserting.
create function geekofio.action_authorise() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    -- A null caller is judged as an agent's, and the column refuses it.
    if not pg_catalog.pg_has_role(
        case when new.caller operator(pg_catalog.=) 'steward'
             then 'geekofio_steward' else 'geekofio_gateway' end::pg_catalog.name,
        'usage')
    then
        raise exception using
            errcode = 'insufficient_privilege',
            message = pg_catalog.format(
                'role %I may not record an action for %L', current_user, new.caller);
    end if;
    return new;
end
$$;

create trigger action_authorise before insert on geekofio.action
    for each row execute function geekofio.action_authorise();
create trigger action_is_final before update or delete or truncate on geekofio.action
    for each statement execute function geekofio.agent_is_final();
create trigger action_held_is_final before update or delete or truncate on geekofio.action_held
    for each statement execute function geekofio.agent_is_final();
create trigger action_allowed_is_final
    before update or delete or truncate on geekofio.action_allowed
    for each statement execute function geekofio.agent_is_final();
create trigger action_end_is_final before update or delete or truncate on geekofio.action_end
    for each statement execute function geekofio.agent_is_final();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.action enable always trigger action_authorise;
alter table geekofio.action enable always trigger action_is_final;
alter table geekofio.action_held enable always trigger action_held_is_final;
alter table geekofio.action_allowed enable always trigger action_allowed_is_final;
alter table geekofio.action_end enable always trigger action_end_is_final;

revoke all on function geekofio.action_authorise() from public;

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
                         'geekofio.action'::pg_catalog.regclass,
                         'geekofio.action_id_seq'::pg_catalog.regclass,
                         'geekofio.action_held'::pg_catalog.regclass,
                         'geekofio.action_allowed'::pg_catalog.regclass,
                         'geekofio.action_end'::pg_catalog.regclass
                     ]::pg_catalog.oid[])
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=)
                         'geekofio.action_authorise()'::pg_catalog.regprocedure::pg_catalog.oid
          ) granted
         cross join lateral pg_catalog.aclexplode(granted.acl) a
          left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
         where a.grantee operator(pg_catalog.<>) granted.owner
    loop
        execute pg_catalog.format('revoke all on %s from %s', target, grantee);
    end loop;
end
$$;

grant select on geekofio.action, geekofio.action_held, geekofio.action_allowed,
    geekofio.action_end to geekofio_gateway, geekofio_steward;
grant insert (caller, key, request_digest) on geekofio.action
    to geekofio_gateway, geekofio_steward;
grant insert (action_id, request_id) on geekofio.action_held to geekofio_gateway;
grant insert (action_id, audit_sequence) on geekofio.action_allowed to geekofio_gateway;
grant insert (action_id, outcome, audit_sequence, result)
    on geekofio.action_end to geekofio_gateway;
grant insert (action_id) on geekofio.ledger_transaction to geekofio_gateway, geekofio_steward;
