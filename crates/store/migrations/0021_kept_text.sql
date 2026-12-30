-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- Text that must be deletable, so it stays out of the audit log. The log may keep the HMAC-SHA-256
-- of a body under its row's key. That fingerprint confirms no guess at the body once no copy of
-- the key remains. After a delete, the write-ahead log, backups, replicas and dead rows keep the
-- key and the body for a time. The body travels as a bound parameter, which a server that logs
-- statement parameters writes to its log, so the deployment must not log parameters for this
-- table's statements. No column holds the body's length.
create table geekofio.kept_text (
    id pg_catalog.int8
        generated always as identity (increment by 1 cache 1 no cycle) primary key,
    -- Two random UUIDs hold 244 random bits.
    key pg_catalog.bytea not null default
        pg_catalog.uuid_send(pg_catalog.gen_random_uuid())
            operator(pg_catalog.||) pg_catalog.uuid_send(pg_catalog.gen_random_uuid()),
    body pg_catalog.text not null,
    written_at pg_catalog.timestamptz not null default pg_catalog.clock_timestamp(),
    -- Whether the writer holds the steward's role, which hides the row from the gateway.
    by_steward pg_catalog.bool not null default pg_catalog.pg_has_role(
        current_user, 'geekofio_steward'::pg_catalog.name, 'usage'),
    constraint kept_text_key_length
        check (pg_catalog.octet_length(key) operator(pg_catalog.>=) 16),
    constraint kept_text_body_size
        check (pg_catalog.octet_length(body) operator(pg_catalog.<=) 4096)
);

-- `analyze` would copy sampled keys and bodies into `pg_statistic`, where they outlast a delete.
alter table geekofio.kept_text
    alter column key set statistics 0,
    alter column body set statistics 0;

alter table geekofio.kept_text enable row level security;

create policy kept_text_steward on geekofio.kept_text
    to geekofio_steward using (true) with check (true);
create policy kept_text_gateway_reads on geekofio.kept_text
    for select to geekofio_gateway using (not by_steward);
create policy kept_text_gateway_writes on geekofio.kept_text
    for insert to geekofio_gateway with check (true);

create function geekofio.kept_text_is_unchanged() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
begin
    raise exception using
        errcode = 'restrict_violation',
        message = 'a kept text is deleted whole, never changed';
end
$$;

create trigger kept_text_is_unchanged before update or truncate on geekofio.kept_text
    for each statement execute function geekofio.kept_text_is_unchanged();

-- `always` keeps it firing under `session_replication_role = replica`.
alter table geekofio.kept_text enable always trigger kept_text_is_unchanged;

revoke all on function geekofio.kept_text_is_unchanged() from public;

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
                         'geekofio.kept_text'::pg_catalog.regclass,
                         'geekofio.kept_text_id_seq'::pg_catalog.regclass
                     ]::pg_catalog.oid[])
              union all
              select 'function ' operator(pg_catalog.||)
                         p.oid::pg_catalog.regprocedure::pg_catalog.text,
                     p.proacl, p.proowner
                from pg_catalog.pg_proc p
               where p.oid operator(pg_catalog.=)
                         'geekofio.kept_text_is_unchanged()'::pg_catalog.regprocedure
                             ::pg_catalog.oid
          ) granted
         cross join lateral pg_catalog.aclexplode(granted.acl) a
          left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
         where a.grantee operator(pg_catalog.<>) granted.owner
    loop
        execute pg_catalog.format('revoke all on %s from %s', target, grantee);
    end loop;
end
$$;

-- The auditor gets nothing: the log is checked without the text. Deleting is a person's act.
grant select on geekofio.kept_text to geekofio_gateway, geekofio_steward;
grant insert (body) on geekofio.kept_text to geekofio_gateway, geekofio_steward;
grant delete on geekofio.kept_text to geekofio_steward;
