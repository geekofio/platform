-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- A person who holds a role stops the system, and does nothing else, charter 3.6.
-- Roles are cluster-wide, so another database's migration can create it at the same moment.
do $$
begin
    if not exists (
        select from pg_catalog.pg_roles
         where rolname operator(pg_catalog.=) 'geekofio_role_holder')
    then
        create role geekofio_role_holder nologin;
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
         where rolname operator(pg_catalog.=) 'geekofio_role_holder'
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

-- Null only for a stop from before the column existed.
alter table geekofio.steward_stop
    add column by_role pg_catalog.text,
    add constraint steward_stop_by_role_known check (
        by_role operator(pg_catalog.=) any (array[
            'geekofio_steward', 'geekofio_role_holder', 'other']::pg_catalog.text[]));

-- The role the writer acts as, never a login's name. It must stay security invoker, or
-- `current_user` would be the function's owner. A writer with neither role is not refused.
create function geekofio.steward_stop_by_role() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    new.by_role := case
        when pg_catalog.pg_has_role(current_user, 'geekofio_steward'::pg_catalog.name, 'usage')
            then 'geekofio_steward'
        when pg_catalog.pg_has_role(
                 current_user, 'geekofio_role_holder'::pg_catalog.name, 'usage')
            then 'geekofio_role_holder'
        else 'other'
    end;
    return new;
end
$$;

create trigger steward_stop_by_role before insert on geekofio.steward_stop
    for each row execute function geekofio.steward_stop_by_role();

-- `always` keeps it firing under `session_replication_role = replica`.
alter table geekofio.steward_stop enable always trigger steward_stop_by_role;

-- `by_steward` marks a person's words, which the gateway does not read.
alter table geekofio.kept_text
    alter column by_steward set default
        pg_catalog.pg_has_role(current_user, 'geekofio_steward'::pg_catalog.name, 'usage')
        or pg_catalog.pg_has_role(
            current_user, 'geekofio_role_holder'::pg_catalog.name, 'usage');

-- The transaction that wrote the text. Set apart from the add, so that no old row gets one.
alter table geekofio.kept_text add column written_in pg_catalog.xid8;
alter table geekofio.kept_text
    alter column written_in set default pg_catalog.pg_current_xact_id();

-- A role holder sees a text only in the transaction that writes it, to fingerprint it and name
-- it in the stop. The time rules out an equal transaction id from before a dump and restore.
create policy kept_text_role_holder_reads on geekofio.kept_text
    for select to geekofio_role_holder using (
        written_in operator(pg_catalog.=) pg_catalog.pg_current_xact_id_if_assigned()
        and written_at operator(pg_catalog.>=) pg_catalog.transaction_timestamp());
create policy kept_text_role_holder_writes on geekofio.kept_text
    for insert to geekofio_role_holder with check (true);

-- A role that could execute a trigger function could attach it to a table of its own.
revoke all on function geekofio.steward_stop_by_role() from public;

do $$
declare
    grantee pg_catalog.text;
begin
    for grantee in
        select coalesce(pg_catalog.quote_ident(r.rolname::pg_catalog.text), 'public')
          from pg_catalog.pg_proc p
         cross join lateral pg_catalog.aclexplode(p.proacl) a
          left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
         where p.oid operator(pg_catalog.=)
                   'geekofio.steward_stop_by_role()'::pg_catalog.regprocedure::pg_catalog.oid
           and a.grantee operator(pg_catalog.<>) p.proowner
    loop
        execute pg_catalog.format(
            'revoke all on function geekofio.steward_stop_by_role() from %s', grantee);
    end loop;
end
$$;

-- An adopted role keeps nothing it was given before.
revoke all on schema geekofio from geekofio_role_holder;
revoke all on all tables in schema geekofio from geekofio_role_holder;
revoke all on all sequences in schema geekofio from geekofio_role_holder;
revoke all on all functions in schema geekofio from geekofio_role_holder;

grant usage on schema geekofio to geekofio_role_holder;
grant select on geekofio.steward_stop, geekofio.steward_resume to geekofio_role_holder;
grant insert (text_id, fingerprint) on geekofio.steward_stop to geekofio_role_holder;
grant insert (body) on geekofio.kept_text to geekofio_role_holder;
grant select (id, key, body, by_steward) on geekofio.kept_text to geekofio_role_holder;
