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

create table public.steward_check_in (
    id bigint generated always as identity primary key,
    checked_in_at timestamptz not null default now(),
    expires_at timestamptz not null,
    constraint steward_check_in_expires_at_finite check (isfinite(expires_at)),
    constraint steward_check_in_expires_after_check_in check (expires_at > checked_in_at)
);

revoke all on public.steward_check_in from public;
grant select on public.steward_check_in to geekofio_gateway;
grant select, insert (expires_at) on public.steward_check_in to geekofio_steward;
