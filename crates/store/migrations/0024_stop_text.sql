-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- A stop's note and a resume's reason live in `kept_text`, where they can be deleted, charter
-- 3.7. The append-only record holds the row's id and the text's keyed fingerprint.

-- The record is append only, so free text already in it could never be deleted.
lock table geekofio.steward_stop, geekofio.steward_resume in access exclusive mode;

do $$
begin
    if exists (select from geekofio.steward_stop) or exists (select from geekofio.steward_resume)
    then
        raise exception using
            errcode = 'object_not_in_prerequisite_state',
            message = 'geekofio.steward_stop or geekofio.steward_resume holds rows, and their '
                'free text is not carried over; recreate the database';
    end if;
end
$$;

alter table geekofio.steward_stop
    drop column note,
    add column text_id pg_catalog.int8,
    add column fingerprint pg_catalog.bytea,
    add constraint steward_stop_note_whole check (
        (text_id is null) operator(pg_catalog.=) (fingerprint is null)),
    add constraint steward_stop_fingerprint_length
        check (pg_catalog.octet_length(fingerprint) operator(pg_catalog.=) 32);

-- No foreign key: the text is deleted while the row that names it stays.
alter table geekofio.steward_resume
    drop column reason,
    add column text_id pg_catalog.int8 not null,
    add column fingerprint pg_catalog.bytea not null,
    add constraint steward_resume_fingerprint_length
        check (pg_catalog.octet_length(fingerprint) operator(pg_catalog.=) 32);

-- A text belongs to one act, so that deleting it removes the words of no other.
create unique index steward_stop_note_once on geekofio.steward_stop (text_id);
create unique index steward_resume_reason_once on geekofio.steward_resume (text_id);

-- What a note or a reason must be when it is written. The arguments are the prefix of the
-- constraint that refuses and the most characters taken. `by_steward` keeps the gateway out.
create function geekofio.steward_text_allowed() returns pg_catalog.trigger
    language plpgsql volatile security invoker set search_path = pg_catalog, pg_temp
as $$
declare
    written pg_catalog.text;
begin
    select t.body into written from geekofio.kept_text t
     where t.id operator(pg_catalog.=) new.text_id and t.by_steward;
    if written is null then
        raise exception using
            errcode = 'check_violation',
            constraint = tg_argv[0] operator(pg_catalog.||) '_kept',
            message = 'the text must be one the steward has kept';
    end if;
    -- The unique indexes cover each table alone. Writers of the two take turns.
    if (tg_table_name operator(pg_catalog.=) 'steward_stop' and exists (
            select from geekofio.steward_resume r
             where r.text_id operator(pg_catalog.=) new.text_id))
        or (tg_table_name operator(pg_catalog.=) 'steward_resume' and exists (
            select from geekofio.steward_stop s
             where s.text_id operator(pg_catalog.=) new.text_id))
    then
        raise exception using
            errcode = 'check_violation',
            constraint = tg_argv[0] operator(pg_catalog.||) '_once',
            message = 'the text already belongs to another act';
    end if;
    if written operator(pg_catalog.!~) '[^ \u00a0\u1680\u2000-\u200a\u202f\u205f\u3000]' then
        raise exception using
            errcode = 'check_violation',
            constraint = tg_argv[0] operator(pg_catalog.||) '_given',
            message = 'the text must not be blank';
    end if;
    if pg_catalog.char_length(written) operator(pg_catalog.>) tg_argv[1]::pg_catalog.int4 then
        raise exception using
            errcode = 'check_violation',
            constraint = tg_argv[0] operator(pg_catalog.||) '_length',
            message = 'the text is too long';
    end if;
    -- Controls, and the characters that hide or reorder text.
    if written operator(pg_catalog.~)
        '[\u0001-\u001f\u007f-\u009f\u00ad\u034f\u061c\u115f\u1160\u17b4\u17b5\u180b-\u180f\u200b-\u200f\u2028-\u202e\u2060-\u206f\u2800\u3164\ufe00-\ufe0f\ufeff\uffa0\U0001d173-\U0001d17a\U000e0000-\U000e0fff]'
    then
        raise exception using
            errcode = 'check_violation',
            constraint = tg_argv[0] operator(pg_catalog.||) '_printable',
            message = 'the text must be one line with no control or invisible characters';
    end if;
    return new;
end
$$;

-- Triggers of one kind fire in the order of their names, so a resume of the wrong stop is
-- refused before its reason is looked at.
create trigger steward_text_allowed before insert on geekofio.steward_stop
    for each row when (new.text_id is not null)
    execute function geekofio.steward_text_allowed('steward_stop_note', '500');
create trigger steward_text_allowed before insert on geekofio.steward_resume
    for each row when (new.text_id is not null)
    execute function geekofio.steward_text_allowed('steward_resume_reason', '1000');

-- `always` keeps them firing under `session_replication_role = replica`.
alter table geekofio.steward_stop enable always trigger steward_text_allowed;
alter table geekofio.steward_resume enable always trigger steward_text_allowed;

revoke all on function geekofio.steward_text_allowed() from public;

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
                   'geekofio.steward_text_allowed()'::pg_catalog.regprocedure::pg_catalog.oid
           and a.grantee operator(pg_catalog.<>) p.proowner
    loop
        execute pg_catalog.format(
            'revoke all on function geekofio.steward_text_allowed() from %s', grantee);
    end loop;
end
$$;

grant insert (text_id, fingerprint) on geekofio.steward_stop to geekofio_steward;
grant insert (stop_id, text_id, fingerprint) on geekofio.steward_resume to geekofio_steward;
