-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- The context is held as `json`, which keeps its text as written, so that the gateway can
-- compare it exactly. Dropping the column drops its check and its grant with it.
-- Requires an empty approval queue.
do $$
begin
    if exists (select from geekofio.approval_request) then
        raise exception using
            errcode = 'object_not_in_prerequisite_state',
            message = '0007_approval_encoding requires an empty geekofio.approval_request';
    end if;
end
$$;

alter table geekofio.approval_request drop column context;
alter table geekofio.approval_request
    add column context pg_catalog.json not null,
    add constraint approval_request_context_at_most_1mib check (
        pg_catalog.octet_length(context::pg_catalog.text) operator(pg_catalog.<=) 1048576);

grant insert (context) on geekofio.approval_request to geekofio_gateway;
