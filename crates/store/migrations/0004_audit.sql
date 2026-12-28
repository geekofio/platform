-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- Text cannot hold a NUL, so `detail` is UTF-8 bytes. `context` is `json`, which keeps its text
-- as written, escaped NUL included. `jsonb` rejects that escape and rewrites the rest.
create table geekofio.audit_entry (
    sequence pg_catalog.int8 not null primary key,
    time_micros pg_catalog.int8 not null,
    chain pg_catalog.text[] not null,
    action pg_catalog.text not null,
    resource pg_catalog.text not null,
    context pg_catalog.json not null,
    outcome pg_catalog.text not null,
    reason pg_catalog.text,
    detail pg_catalog.bytea,
    previous_hash pg_catalog.bytea not null,
    hash pg_catalog.bytea not null,
    constraint audit_entry_time_after_1970
        check (time_micros operator(pg_catalog.>=) 0),
    constraint audit_entry_outcome_known check (
        outcome operator(pg_catalog.=) 'allow'
        or outcome operator(pg_catalog.=) 'needs_approval'
        or outcome operator(pg_catalog.=) 'deny'),
    constraint audit_entry_reason_only_for_deny
        check ((reason is not null) operator(pg_catalog.=) (outcome operator(pg_catalog.=) 'deny')),
    constraint audit_entry_detail_only_for_deny
        check ((detail is not null) operator(pg_catalog.=) (outcome operator(pg_catalog.=) 'deny')),
    constraint audit_entry_reason_known check (
        reason operator(pg_catalog.=) any (array[
            'lease_lapsed', 'empty_chain', 'invalid_request', 'invalid_entities',
            'missing_entity', 'unreadable_value', 'evaluation_error', 'not_permitted'
        ]::pg_catalog.text[])),
    constraint audit_entry_context_is_a_record
        check (pg_catalog.starts_with(context::pg_catalog.text, '[[null,"record",')),
    constraint audit_entry_chain_without_null
        check (pg_catalog.array_position(chain, null::pg_catalog.text) is null),
    constraint audit_entry_previous_hash_length
        check (pg_catalog.octet_length(previous_hash) operator(pg_catalog.=) 32),
    constraint audit_entry_hash_length
        check (pg_catalog.octet_length(hash) operator(pg_catalog.=) 32)
);

-- Each entry takes the next number and names the hash before it. Two sessions that read the
-- same last entry take the same number, and the primary key refuses the second.
create function geekofio.audit_entry_follows() returns trigger
    language plpgsql volatile security invoker
    set search_path = pg_catalog, pg_temp
as $$
declare
    last pg_catalog.record;
    next_sequence pg_catalog.int8 := 0;
    last_hash pg_catalog.bytea := pg_catalog.decode(pg_catalog.repeat('00', 32), 'hex');
begin
    select sequence, hash into last
      from geekofio.audit_entry
     order by sequence desc
     limit 1;
    if found then
        next_sequence := last.sequence operator(pg_catalog.+) 1::pg_catalog.int8;
        last_hash := last.hash;
    end if;
    if (new.sequence operator(pg_catalog.=) next_sequence) is not true then
        raise exception using
            errcode = 'check_violation',
            constraint = 'audit_entry_next_sequence',
            message = 'an audit entry must take the next sequence number';
    end if;
    if (new.previous_hash operator(pg_catalog.=) last_hash) is not true then
        raise exception using
            errcode = 'check_violation',
            constraint = 'audit_entry_previous_hash_links',
            message = 'an audit entry must name the hash of the entry before it';
    end if;
    return new;
end
$$;

create function geekofio.audit_entry_is_final() returns trigger
    language plpgsql volatile security invoker
    set search_path = pg_catalog, pg_temp
as $$
begin
    raise exception using
        errcode = 'restrict_violation',
        message = 'the audit log is append only';
end
$$;

create trigger audit_entry_follows
    before insert on geekofio.audit_entry
    for each row execute function geekofio.audit_entry_follows();
create trigger audit_entry_is_final
    before update or delete or truncate on geekofio.audit_entry
    for each statement execute function geekofio.audit_entry_is_final();
-- `session_replication_role` skips an ordinary trigger.
alter table geekofio.audit_entry enable always trigger audit_entry_follows;
alter table geekofio.audit_entry enable always trigger audit_entry_is_final;

-- A new function is open to everyone, and default privileges can hand it or a new table to
-- any role, so take back every grant.
revoke all on function geekofio.audit_entry_follows() from public;
revoke all on function geekofio.audit_entry_is_final() from public;
do $$
declare
    target pg_catalog.text;
    grantee pg_catalog.text;
begin
    for target, grantee in
        select granted.target,
               coalesce(pg_catalog.quote_ident(r.rolname::pg_catalog.text), 'public')
          from (
              select 'table geekofio.audit_entry'::pg_catalog.text as target,
                     relacl as acl, relowner as owner
                from pg_catalog.pg_class
               where oid operator(pg_catalog.=)
                         'geekofio.audit_entry'::pg_catalog.regclass::pg_catalog.oid
              union all
              select pg_catalog.format('function %s', oid::pg_catalog.regprocedure),
                     proacl, proowner
                from pg_catalog.pg_proc
               where oid operator(pg_catalog.=)
                         'geekofio.audit_entry_follows()'::pg_catalog.regprocedure::pg_catalog.oid
                  or oid operator(pg_catalog.=)
                         'geekofio.audit_entry_is_final()'::pg_catalog.regprocedure::pg_catalog.oid
          ) granted
         cross join lateral pg_catalog.aclexplode(granted.acl) a
          left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
         where a.grantee operator(pg_catalog.<>) granted.owner
    loop
        execute pg_catalog.format('revoke all on %s from %s', target, grantee);
    end loop;
end
$$;

grant select, insert on geekofio.audit_entry to geekofio_gateway;
grant select on geekofio.audit_entry to geekofio_steward;
