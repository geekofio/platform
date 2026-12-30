-- This runs on the migrator's search path, so every name and operator here is schema-qualified.

-- Retiring a subordinate returns what its account has free. That has to be read under the
-- account's lock, or a cost that lands before the return leaves too little to give back. No role
-- may update an account, so none can lock one itself. Definer, to take the lock.
create function geekofio.ledger_hold_return(child pg_catalog.text) returns pg_catalog.int8
    language plpgsql volatile security definer set search_path = pg_catalog, pg_temp
as $$
declare
    free pg_catalog.int8;
begin
    -- The pair a return moves between, in id order, as `ledger_apply` locks them.
    perform from geekofio.ledger_account a
      where a.agent_uid operator(pg_catalog.=) child
         or a.id operator(pg_catalog.=) (
             select c.parent_id from geekofio.ledger_account c
              where c.agent_uid operator(pg_catalog.=) child)
      order by a.id
        for no key update;
    -- A statement of its own, so that it sees what was committed during the wait. An agent
    -- with no account gives null.
    select a.balance_micros operator(pg_catalog.-) a.reserved_micros into free
      from geekofio.ledger_account a
     where a.agent_uid operator(pg_catalog.=) child;
    return free;
end
$$;

revoke all on function geekofio.ledger_hold_return(pg_catalog.text) from public;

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
                   'geekofio.ledger_hold_return(pg_catalog.text)'::pg_catalog.regprocedure
                       ::pg_catalog.oid
           and a.grantee operator(pg_catalog.<>) p.proowner
    loop
        execute pg_catalog.format(
            'revoke all on function geekofio.ledger_hold_return(pg_catalog.text) from %s',
            grantee);
    end loop;
end
$$;

grant execute on function geekofio.ledger_hold_return(pg_catalog.text) to geekofio_gateway;
