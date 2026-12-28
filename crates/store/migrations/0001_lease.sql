-- Roles are cluster-wide, so another database's migration can create one at the same moment.
do $$
declare
    name text;
begin
    foreach name in array array['geekofio_gateway', 'geekofio_steward'] loop
        begin
            if not exists (select from pg_roles where rolname = name) then
                execute format('create role %I nologin', name);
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
    role record;
begin
    for role in
        select * from pg_roles where rolname in ('geekofio_gateway', 'geekofio_steward')
    loop
        if role.rolsuper or role.rolcreaterole or role.rolcreatedb or role.rolreplication
            or role.rolbypassrls or role.rolcanlogin
        then
            raise exception 'role % has attributes it must not have', role.rolname;
        end if;
        if role.rolname = 'geekofio_gateway' and exists (
            select from pg_roles other
             where other.oid <> role.oid and pg_has_role(role.oid, other.oid, 'member'))
        then
            raise exception 'role % is a member of another role', role.rolname;
        end if;
    end loop;
end
$$;

create table public.steward_check_in (
    id bigint generated always as identity primary key,
    checked_in_at timestamptz not null default now(),
    expires_at timestamptz not null,
    constraint steward_check_in_expires_at_finite check (isfinite(expires_at)),
    constraint steward_check_in_expires_after_check_in check (expires_at > checked_in_at)
);

-- Default privileges can hand a new table or sequence to any role, so take back every grant.
do $$
declare
    relation regclass;
    grantee text;
begin
    for relation, grantee in
        select distinct c.oid::regclass, coalesce(quote_ident(r.rolname), 'public')
          from pg_class c
         cross join lateral aclexplode(c.relacl) a
          left join pg_roles r on r.oid = a.grantee
         where c.oid in (
                   'public.steward_check_in'::regclass,
                   'public.steward_check_in_id_seq'::regclass)
           and a.grantee <> c.relowner
    loop
        execute format('revoke all on %s from %s', relation, grantee);
    end loop;
end
$$;
revoke all on public.steward_check_in from geekofio_gateway, geekofio_steward;
grant select on public.steward_check_in to geekofio_gateway;
grant select, insert (expires_at) on public.steward_check_in to geekofio_steward;
