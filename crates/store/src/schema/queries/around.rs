//! What reaches this release's tables from outside its schemas, with its owner's rights.

// A view or a rule records what it reads and writes. A function body records nothing, so every
// security definer function the application's roles can run is listed. A trigger, an aggregate
// and a range's `subtype_diff` run their function without checking EXECUTE.
pub(super) const WAYS_AROUND: &str = "
    , reaching (oid) as (
        select d.objid
          from pg_catalog.pg_depend d
          join relations r on r.oid operator(pg_catalog.=) d.refobjid
         where d.classid operator(pg_catalog.=) 'pg_catalog.pg_rewrite'::pg_catalog.regclass
           and d.refclassid operator(pg_catalog.=) 'pg_catalog.pg_class'::pg_catalog.regclass
    ), aggregated (aggregate, part) as (
        select a.aggfnoid::pg_catalog.oid, part.oid
          from pg_catalog.pg_aggregate a
         cross join lateral pg_catalog.unnest(array[
                   a.aggtransfn, a.aggfinalfn, a.aggcombinefn,
                   a.aggmtransfn, a.aggminvtransfn, a.aggmfinalfn
               ]::pg_catalog.oid[]) part (oid)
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
                           select from app_roles t where t.oid operator(pg_catalog.=) x.grantee))
            or exists (
                select from pg_catalog.pg_trigger g
                 where g.tgfoid operator(pg_catalog.=) p.oid)
            or exists (
                select from aggregated a where a.part operator(pg_catalog.=) p.oid)
            or exists (
                select from pg_catalog.pg_range g
                 where g.rngsubdiff::pg_catalog.oid operator(pg_catalog.=) p.oid))
     union all
    -- A trigger anywhere else that runs one of ours writes where ours would, unchecked.
    select 'outside trigger',
           pg_catalog.concat(
               pg_catalog.quote_ident(g.tgname::pg_catalog.text), ' on ',
               pg_catalog.quote_ident(n.nspname::pg_catalog.text), '.',
               pg_catalog.quote_ident(c.relname::pg_catalog.text)),
           'exists', 'yes'
      from pg_catalog.pg_trigger g
      join pg_catalog.pg_class c on c.oid operator(pg_catalog.=) g.tgrelid
      join pg_catalog.pg_namespace n on n.oid operator(pg_catalog.=) c.relnamespace
     where exists (select from functions f where f.oid operator(pg_catalog.=) g.tgfoid)
       and not exists (select from ours o where o.oid operator(pg_catalog.=) n.oid)
     union all
    select 'outside aggregate',
           pg_catalog.concat(
               e.name, '.', pg_catalog.quote_ident(p.proname::pg_catalog.text),
               '(', pg_catalog.pg_get_function_identity_arguments(p.oid), ')'),
           'exists', 'yes'
      from elsewhere e
      join pg_catalog.pg_proc p on p.pronamespace operator(pg_catalog.=) e.oid
     where exists (
               select from aggregated a
                 join functions f on f.oid operator(pg_catalog.=) a.part
                where a.aggregate operator(pg_catalog.=) p.oid)
     union all
    select 'outside schema', pg_catalog.concat(e.name, ' owned by ', t.name), 'exists', 'yes'
      from elsewhere e
      join pg_catalog.pg_namespace n on n.oid operator(pg_catalog.=) e.oid
      join app_roles t on t.oid operator(pg_catalog.=) n.nspowner
";
