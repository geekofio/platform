-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- Roles are cluster-wide, so another database's migration can create one at the same moment.
do $$
declare
    name pg_catalog.text;
begin
    foreach name in array array['geekofio_gateway', 'geekofio_steward']::pg_catalog.text[] loop
        begin
            if not exists (
                select from pg_catalog.pg_roles where rolname operator(pg_catalog.=) name)
            then
                execute pg_catalog.format('create role %I nologin', name);
            end if;
        exception
            when duplicate_object or unique_violation then null;
        end;
    end loop;
end
$$;

-- Existing roles are adopted. Refuse dangerous attributes, or a gateway with any membership.
do $$
declare
    role pg_catalog.record;
begin
    for role in
        select * from pg_catalog.pg_roles
         where rolname operator(pg_catalog.=) 'geekofio_gateway'
            or rolname operator(pg_catalog.=) 'geekofio_steward'
    loop
        if role.rolsuper or role.rolcreaterole or role.rolcreatedb or role.rolreplication
            or role.rolbypassrls or role.rolcanlogin
        then
            raise exception 'role % has attributes it must not have', role.rolname;
        end if;
        if role.rolname operator(pg_catalog.=) 'geekofio_gateway' and exists (
            select from pg_catalog.pg_roles other
             where other.oid operator(pg_catalog.<>) role.oid
               and pg_catalog.pg_has_role(role.oid, other.oid, 'member'))
        then
            raise exception 'role % is a member of another role', role.rolname;
        end if;
    end loop;
    -- Whoever runs this owns the lease.
    if current_user operator(pg_catalog.=) 'geekofio_gateway' then
        raise exception 'role geekofio_gateway must not own the lease';
    end if;
end
$$;

create schema geekofio;

-- The latest check-in is the highest id, so ids must be handed out in order across sessions.
create table geekofio.steward_check_in (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    checked_in_at pg_catalog.timestamptz not null default pg_catalog.now(),
    expires_at pg_catalog.timestamptz not null,
    constraint steward_check_in_expires_at_finite check (pg_catalog.isfinite(expires_at)),
    constraint steward_check_in_expires_after_check_in
        check (expires_at operator(pg_catalog.>) checked_in_at)
);

-- Default privileges can hand a new schema, table or sequence to any role, so take back
-- every grant.
do $$
declare
    target pg_catalog.text;
    grantee pg_catalog.text;
begin
    for target, grantee in
        select granted.target,
               coalesce(pg_catalog.quote_ident(r.rolname::pg_catalog.text), 'public')
          from (
              select 'schema geekofio'::pg_catalog.text as target, nspacl as acl, nspowner as owner
                from pg_catalog.pg_namespace
               where nspname operator(pg_catalog.=) 'geekofio'
              union all
              select c.oid::pg_catalog.regclass::pg_catalog.text, c.relacl, c.relowner
                from pg_catalog.pg_class c
               where c.oid operator(pg_catalog.=)
                         'geekofio.steward_check_in'::pg_catalog.regclass::pg_catalog.oid
                  or c.oid operator(pg_catalog.=)
                         'geekofio.steward_check_in_id_seq'::pg_catalog.regclass::pg_catalog.oid
          ) granted
         cross join lateral pg_catalog.aclexplode(granted.acl) a
          left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
         where a.grantee operator(pg_catalog.<>) granted.owner
    loop
        execute pg_catalog.format('revoke all on %s from %s', target, grantee);
    end loop;
end
$$;

grant usage on schema geekofio to geekofio_gateway, geekofio_steward;
grant select on geekofio.steward_check_in to geekofio_gateway;
grant select, insert (expires_at) on geekofio.steward_check_in to geekofio_steward;
