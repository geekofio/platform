-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- A role that reads the audit log and does nothing else, for checking it from outside.
-- Roles are cluster-wide, so another database's migration can create it at the same moment.
do $$
begin
    if not exists (
        select from pg_catalog.pg_roles where rolname operator(pg_catalog.=) 'geekofio_auditor')
    then
        create role geekofio_auditor nologin;
    end if;
exception
    when duplicate_object or unique_violation then null;
end
$$;

-- An existing role is adopted. Refuse dangerous attributes or any membership.
do $$
declare
    role pg_catalog.record;
begin
    for role in
        select * from pg_catalog.pg_roles
         where rolname operator(pg_catalog.=) 'geekofio_auditor'
    loop
        if role.rolsuper or role.rolcreaterole or role.rolcreatedb or role.rolreplication
            or role.rolbypassrls or role.rolcanlogin
        then
            raise exception 'role % has attributes it must not have', role.rolname;
        end if;
        if exists (
            select from pg_catalog.pg_roles other
             where other.oid operator(pg_catalog.<>) role.oid
               and pg_catalog.pg_has_role(role.oid, other.oid, 'member'))
        then
            raise exception 'role % is a member of another role', role.rolname;
        end if;
    end loop;
end
$$;

grant usage on schema geekofio to geekofio_auditor;
grant select on geekofio.audit_entry to geekofio_auditor;
