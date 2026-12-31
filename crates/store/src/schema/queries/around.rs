//! What reaches this release's tables from outside its schemas, with its owner's rights.

// A view or a rule records what it reads and writes. A function body records nothing, so every
// security definer function the three roles can run, or that a trigger runs, is listed.
pub(super) const WAYS_AROUND: &str = "
    , reaching (oid) as (
        select d.objid
          from pg_catalog.pg_depend d
          join relations r on r.oid operator(pg_catalog.=) d.refobjid
         where d.classid operator(pg_catalog.=) 'pg_catalog.pg_rewrite'::pg_catalog.regclass
           and d.refclassid operator(pg_catalog.=) 'pg_catalog.pg_class'::pg_catalog.regclass
    )
    select case c.relkind
                when 'v'::pg_catalog.\"char\" then 'outside view'
                when 'm'::pg_catalog.\"char\" then 'outside materialized view'
                else 'outside rule' end,
           pg_catalog.concat(
               case when c.relkind operator(pg_catalog.<>) all (
                        array['v', 'm']::pg_catalog.\"char\"[])
                    then pg_catalog.concat(
                        pg_catalog.quote_ident(w.rulename::pg_catalog.text), ' on ') end,
               e.name, '.', pg_catalog.quote_ident(c.relname::pg_catalog.text)),
           'exists', 'yes'
      from elsewhere e
      join pg_catalog.pg_class c on c.relnamespace operator(pg_catalog.=) e.oid
      join pg_catalog.pg_rewrite w on w.ev_class operator(pg_catalog.=) c.oid
     where exists (select from reaching x where x.oid operator(pg_catalog.=) w.oid)
     union all
    select 'outside function',
           pg_catalog.concat(
               e.name, '.', pg_catalog.quote_ident(p.proname::pg_catalog.text),
               '(', pg_catalog.pg_get_function_identity_arguments(p.oid), ')'),
           'exists', 'yes'
      from elsewhere e
      join pg_catalog.pg_proc p on p.pronamespace operator(pg_catalog.=) e.oid
     where p.prosecdef
       and (exists (
                select from pg_catalog.aclexplode(
                           coalesce(p.proacl, pg_catalog.acldefault('f', p.proowner))) x
                 where x.grantee operator(pg_catalog.=) 0::pg_catalog.oid
                    or exists (
                           select from three t where t.oid operator(pg_catalog.=) x.grantee))
            or exists (
                select from pg_catalog.pg_trigger g
                 where g.tgfoid operator(pg_catalog.=) p.oid))
     union all
    select 'outside schema', pg_catalog.concat(e.name, ' owned by ', t.name), 'exists', 'yes'
      from elsewhere e
      join pg_catalog.pg_namespace n on n.oid operator(pg_catalog.=) e.oid
      join three t on t.oid operator(pg_catalog.=) n.nspowner
";
