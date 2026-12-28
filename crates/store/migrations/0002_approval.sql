-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

create table geekofio.approval_request (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    requested_at pg_catalog.timestamptz not null default pg_catalog.now(),
    expires_at pg_catalog.timestamptz not null,
    chain pg_catalog.text[] not null,
    action pg_catalog.text not null,
    resource pg_catalog.text not null,
    context pg_catalog.jsonb not null,
    digest pg_catalog.bytea not null,
    -- What a decision's foreign key points at, so a decision carries this request's digest.
    constraint approval_request_id_digest unique (id, digest),
    constraint approval_request_expires_at_finite check (pg_catalog.isfinite(expires_at)),
    constraint approval_request_expires_after_request
        check (expires_at operator(pg_catalog.>) requested_at),
    -- Hours, so that the limit does not move with the session's time zone.
    constraint approval_request_expires_within_30_days check (
        expires_at operator(pg_catalog.<=)
            (requested_at operator(pg_catalog.+) '720 hours'::pg_catalog.interval)),
    -- A null or nested chain would make the whole pending list unreadable.
    constraint approval_request_chain_flat_and_whole check (
        pg_catalog.cardinality(chain) operator(pg_catalog.>) 0
        and pg_catalog.array_ndims(chain) operator(pg_catalog.=) 1
        and pg_catalog.array_lower(chain, 1) operator(pg_catalog.=) 1
        and pg_catalog.array_position(chain, null) is null),
    -- A few bytes of `jsonb` can print as 131,072 digits, and one string stops at 1 GB.
    constraint approval_request_context_at_most_1mib check (
        pg_catalog.octet_length(context::pg_catalog.text) operator(pg_catalog.<=) 1048576),
    constraint approval_request_digest_sha256
        check (pg_catalog.octet_length(digest) operator(pg_catalog.=) 32)
);

create table geekofio.approval_decision (
    request_id pg_catalog.int8 primary key,
    decided_at pg_catalog.timestamptz not null default pg_catalog.now(),
    approved pg_catalog.bool not null,
    digest pg_catalog.bytea not null,
    constraint approval_decision_matches_request
        foreign key (request_id, digest) references geekofio.approval_request (id, digest)
);

create table geekofio.approval_use (
    request_id pg_catalog.int8 primary key
        constraint approval_use_of_a_request references geekofio.approval_request (id),
    used_at pg_catalog.timestamptz not null default pg_catalog.now()
);

-- A check constraint cannot read another table or the clock, so triggers do. The clock is
-- the wall clock, because `now()` stands still for as long as a transaction stays open.
create function geekofio.approval_decision_in_time() returns pg_catalog.trigger
    language plpgsql set search_path = pg_catalog, pg_temp as
$$
begin
    if not exists (
        select from geekofio.approval_request r
         where r.id operator(pg_catalog.=) new.request_id
           and r.expires_at operator(pg_catalog.>) pg_catalog.clock_timestamp())
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'approval_decision_before_expiry',
            message = 'no unexpired request to decide';
    end if;
    return new;
end
$$;

create trigger approval_decision_in_time before insert on geekofio.approval_decision
    for each row execute function geekofio.approval_decision_in_time();
-- Runs again at commit, after any wait. `set constraints all immediate` moves it to the insert.
create constraint trigger approval_decision_still_in_time after insert
    on geekofio.approval_decision deferrable initially deferred
    for each row execute function geekofio.approval_decision_in_time();

create function geekofio.approval_use_allowed() returns pg_catalog.trigger
    language plpgsql set search_path = pg_catalog, pg_temp as
$$
begin
    if not exists (
        select from geekofio.approval_request r
          join geekofio.approval_decision d on d.request_id operator(pg_catalog.=) r.id
         where r.id operator(pg_catalog.=) new.request_id
           and d.approved
           and r.expires_at operator(pg_catalog.>) pg_catalog.clock_timestamp())
    then
        raise exception using
            errcode = 'check_violation',
            constraint = 'approval_use_approved',
            message = 'no unexpired approval to use';
    end if;
    return new;
end
$$;

create trigger approval_use_allowed before insert on geekofio.approval_use
    for each row execute function geekofio.approval_use_allowed();
-- Runs again at commit, after any wait. `set constraints all immediate` moves it to the insert.
create constraint trigger approval_use_still_allowed after insert
    on geekofio.approval_use deferrable initially deferred
    for each row execute function geekofio.approval_use_allowed();

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.approval_decision enable always trigger approval_decision_in_time;
alter table geekofio.approval_decision enable always trigger approval_decision_still_in_time;
alter table geekofio.approval_use enable always trigger approval_use_allowed;
alter table geekofio.approval_use enable always trigger approval_use_still_allowed;

-- Take back every grant, as for the lease. A new function is executable by `public`
-- without an entry in its access list.
revoke all on function geekofio.approval_decision_in_time() from public;
revoke all on function geekofio.approval_use_allowed() from public;

do $$
declare
    target pg_catalog.text;
    grantee pg_catalog.text;
begin
    for target, grantee in
        select granted.target,
               coalesce(pg_catalog.quote_ident(r.rolname::pg_catalog.text), 'public')
          from (
              select pg_catalog.format('%s', c.oid::pg_catalog.regclass) as target,
                     c.relacl as acl, c.relowner as owner
                from pg_catalog.pg_class c
               where c.oid operator(pg_catalog.=)
                         'geekofio.approval_request'::pg_catalog.regclass::pg_catalog.oid
                  or c.oid operator(pg_catalog.=)
                         'geekofio.approval_request_id_seq'::pg_catalog.regclass::pg_catalog.oid
                  or c.oid operator(pg_catalog.=)
                         'geekofio.approval_decision'::pg_catalog.regclass::pg_catalog.oid
                  or c.oid operator(pg_catalog.=)
                         'geekofio.approval_use'::pg_catalog.regclass::pg_catalog.oid
              union all
              select pg_catalog.format('function %s', p.oid::pg_catalog.regprocedure),
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=)
                         'geekofio.approval_decision_in_time()'
                             ::pg_catalog.regprocedure::pg_catalog.oid
                  or p.oid operator(pg_catalog.=)
                         'geekofio.approval_use_allowed()'
                             ::pg_catalog.regprocedure::pg_catalog.oid
          ) granted
         cross join lateral pg_catalog.aclexplode(granted.acl) a
          left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
         where a.grantee operator(pg_catalog.<>) granted.owner
    loop
        execute pg_catalog.format('revoke all on %s from %s', target, grantee);
    end loop;
end
$$;

grant select on geekofio.approval_request, geekofio.approval_decision, geekofio.approval_use
    to geekofio_gateway, geekofio_steward;
grant insert (expires_at, chain, action, resource, context, digest)
    on geekofio.approval_request to geekofio_gateway;
grant insert (request_id, approved, digest) on geekofio.approval_decision to geekofio_steward;
grant insert (request_id) on geekofio.approval_use to geekofio_gateway;
