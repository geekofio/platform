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
        constraint action_held_once primary key
        constraint action_held_of_an_action references geekofio.action (id),
    request_id pg_catalog.int8 not null
        constraint action_held_request_once unique
        constraint action_held_of_a_request references geekofio.approval_request (id)
);

-- An action was logged as allowed before its effect, which leaves the database. The log entries
-- named here and below have no foreign key, so that the log's owner can still rebuild it alone.
create table geekofio.action_allowed (
    action_id pg_catalog.int8
        constraint action_allowed_once primary key
        constraint action_allowed_of_an_action references geekofio.action (id),
    audit_sequence pg_catalog.int8 not null,
    constraint action_allowed_entry_once unique (audit_sequence)
);

-- How an action ended, the entry that says so, and what a retry is answered with.
create table geekofio.action_end (
    action_id pg_catalog.int8
        constraint action_end_once primary key
        constraint action_end_of_an_action references geekofio.action (id),
    outcome pg_catalog.text not null,
    audit_sequence pg_catalog.int8 not null,
    result pg_catalog.json,
    constraint action_end_entry_once unique (audit_sequence),
    constraint action_end_outcome_known check (outcome operator(pg_catalog.=) any
        (array['refused', 'done', 'failed']::pg_catalog.text[])),
    constraint action_end_result_small
        check (pg_catalog.octet_length(result::pg_catalog.text) operator(pg_catalog.<=) 4096)
);

comment on column geekofio.action_end.result is
    'What a retry is answered with. Never a body or a secret: no row here can be removed.';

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

-- The rows that say what became of one action take turns on its row, so that none is held or
-- allowed once it has ended. Definer, to lock the action, which no role may update.
create function geekofio.action_open() returns pg_catalog.trigger
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    acted geekofio.action;
begin
    -- An older snapshot would not show an end committed during the wait below.
    if (pg_catalog.current_setting('transaction_isolation')
            operator(pg_catalog.=) 'read committed') is not true then
        raise exception using
            errcode = 'feature_not_supported',
            message = 'an action is recorded at read committed only';
    end if;
    select * into acted from geekofio.action a
     where a.id operator(pg_catalog.=) new.action_id
       for no key update;
    -- A replica session skips foreign keys.
    if not found then
        raise exception using
            errcode = 'foreign_key_violation',
            constraint = tg_table_name::pg_catalog.text operator(pg_catalog.||) '_of_an_action',
            message = 'no such action';
    end if;
    if acted.caller operator(pg_catalog.=) 'steward' then
        raise exception using
            errcode = 'check_violation',
            constraint = 'action_record_not_the_stewards',
            message = 'nothing records what became of a steward''s action';
    end if;
    if tg_table_name operator(pg_catalog.<>) 'action_end' and exists (
        select from geekofio.action_end e
         where e.action_id operator(pg_catalog.=) new.action_id)
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'action_not_ended',
            message = 'the action has ended';
    end if;
    return new;
end
$$;

create function geekofio.action_names_an_entry() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    -- A null is left for the column to refuse.
    if new.audit_sequence is not null and not exists (
        select from geekofio.audit_entry e
         where e.sequence operator(pg_catalog.=) new.audit_sequence)
    then
        raise exception using
            errcode = 'foreign_key_violation',
            constraint = tg_table_name::pg_catalog.text operator(pg_catalog.||) '_of_an_entry',
            message = 'no such log entry';
    end if;
    return new;
end
$$;

-- A replica session skips foreign keys.
create function geekofio.action_names_a_request() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    -- A null is left for the column to refuse.
    if new.request_id is not null and not exists (
        select from geekofio.approval_request r
         where r.id operator(pg_catalog.=) new.request_id)
    then
        raise exception using
            errcode = 'foreign_key_violation',
            constraint = 'action_held_of_a_request',
            message = 'no such approval request';
    end if;
    return new;
end
$$;

-- A replica session skips foreign keys.
create function geekofio.action_of_a_movement() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    if not exists (
        select from geekofio.action a where a.id operator(pg_catalog.=) new.action_id)
    then
        raise exception using
            errcode = 'foreign_key_violation',
            constraint = 'ledger_transaction_of_an_action',
            message = 'no such action';
    end if;
    return new;
end
$$;

create trigger action_authorise before insert on geekofio.action
    for each row execute function geekofio.action_authorise();
create trigger action_open before insert on geekofio.action_held
    for each row execute function geekofio.action_open();
create trigger action_open before insert on geekofio.action_allowed
    for each row execute function geekofio.action_open();
create trigger action_open before insert on geekofio.action_end
    for each row execute function geekofio.action_open();
create trigger action_names_an_entry before insert on geekofio.action_allowed
    for each row execute function geekofio.action_names_an_entry();
create trigger action_names_an_entry before insert on geekofio.action_end
    for each row execute function geekofio.action_names_an_entry();
create trigger action_names_a_request before insert on geekofio.action_held
    for each row execute function geekofio.action_names_a_request();
create trigger action_of_a_movement before insert on geekofio.ledger_transaction
    for each row when (new.action_id is not null)
    execute function geekofio.action_of_a_movement();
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
alter table geekofio.action_held enable always trigger action_open;
alter table geekofio.action_allowed enable always trigger action_open;
alter table geekofio.action_end enable always trigger action_open;
alter table geekofio.action_allowed enable always trigger action_names_an_entry;
alter table geekofio.action_end enable always trigger action_names_an_entry;
alter table geekofio.ledger_transaction enable always trigger action_of_a_movement;
alter table geekofio.action_held enable always trigger action_names_a_request;

revoke all on function geekofio.action_authorise() from public;
revoke all on function geekofio.action_names_a_request() from public;
revoke all on function geekofio.action_names_an_entry() from public;
revoke all on function geekofio.action_of_a_movement() from public;
revoke all on function geekofio.action_open() from public;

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
               where p.oid operator(pg_catalog.=) any (array[
                         'geekofio.action_authorise()'::pg_catalog.regprocedure,
                         'geekofio.action_names_a_request()'::pg_catalog.regprocedure,
                         'geekofio.action_names_an_entry()'::pg_catalog.regprocedure,
                         'geekofio.action_of_a_movement()'::pg_catalog.regprocedure,
                         'geekofio.action_open()'::pg_catalog.regprocedure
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

grant select on geekofio.action, geekofio.action_held, geekofio.action_allowed,
    geekofio.action_end to geekofio_gateway, geekofio_steward;
grant insert (caller, key, request_digest) on geekofio.action
    to geekofio_gateway, geekofio_steward;
grant insert (action_id, request_id) on geekofio.action_held to geekofio_gateway;
grant insert (action_id, audit_sequence) on geekofio.action_allowed to geekofio_gateway;
grant insert (action_id, outcome, audit_sequence, result)
    on geekofio.action_end to geekofio_gateway;
grant insert (action_id) on geekofio.ledger_transaction to geekofio_gateway, geekofio_steward;
