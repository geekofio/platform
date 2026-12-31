//! What could answer in place of something this release defines.

// Casts belong to no schema, and only a superuser can add to `pg_catalog`. OIDs from 16384 up
// are made after the cluster was.
pub(super) const LOOK_ALIKES: &str = "
    , outsiders (kind, object) as (
        select 'function', pg_catalog.concat(
                   e.name, '.', pg_catalog.quote_ident(p.proname::pg_catalog.text),
                   '(', pg_catalog.pg_get_function_identity_arguments(p.oid), ')')
          from elsewhere e
          join pg_catalog.pg_proc p on p.pronamespace operator(pg_catalog.=) e.oid
         where exists (
                   select from functions f
                     join pg_catalog.pg_proc q on q.oid operator(pg_catalog.=) f.oid
                    where q.proname operator(pg_catalog.=) p.proname)
         union all
        select 'relation', pg_catalog.concat(
                   e.name, '.', pg_catalog.quote_ident(c.relname::pg_catalog.text))
          from elsewhere e
          join pg_catalog.pg_class c on c.relnamespace operator(pg_catalog.=) e.oid
         where c.relkind operator(pg_catalog.<>) all (array['i', 'I']::pg_catalog.\"char\"[])
           and exists (
                   select from relations r
                     join pg_catalog.pg_class d on d.oid operator(pg_catalog.=) r.oid
                    where d.relname operator(pg_catalog.=) c.relname)
         union all
        select 'type', pg_catalog.concat(
                   e.name, '.', pg_catalog.quote_ident(y.typname::pg_catalog.text))
          from elsewhere e
          join pg_catalog.pg_type y on y.typnamespace operator(pg_catalog.=) e.oid
         where y.typrelid operator(pg_catalog.=) 0::pg_catalog.oid
           and y.typelem operator(pg_catalog.=) 0::pg_catalog.oid
           and exists (
                   select from relations r
                     join pg_catalog.pg_class d on d.oid operator(pg_catalog.=) r.oid
                    where d.relname operator(pg_catalog.=) y.typname)
         union all
        select 'operator', x.identity
          from elsewhere e
          join pg_catalog.pg_operator p on p.oprnamespace operator(pg_catalog.=) e.oid
         cross join lateral pg_catalog.pg_identify_object(
                   'pg_catalog.pg_operator'::pg_catalog.regclass, p.oid, 0) x
         union all
        select 'cast', x.identity
          from pg_catalog.pg_cast c
         cross join lateral pg_catalog.pg_identify_object(
                   'pg_catalog.pg_cast'::pg_catalog.regclass, c.oid, 0) x
         where c.oid operator(pg_catalog.>=) 16384::pg_catalog.oid
         union all
        select x.type, x.identity
          from (
              select 'pg_catalog.pg_proc'::pg_catalog.regclass as class, oid,
                     pronamespace as space
                from pg_catalog.pg_proc
               union all
              select 'pg_catalog.pg_operator'::pg_catalog.regclass, oid, oprnamespace
                from pg_catalog.pg_operator
               union all
              select 'pg_catalog.pg_class'::pg_catalog.regclass, oid, relnamespace
                from pg_catalog.pg_class
               union all
              select 'pg_catalog.pg_type'::pg_catalog.regclass, oid, typnamespace
                from pg_catalog.pg_type
          ) made
         cross join lateral pg_catalog.pg_identify_object(made.class, made.oid, 0) x
         where made.oid operator(pg_catalog.>=) 16384::pg_catalog.oid
           and made.space operator(pg_catalog.=)
                   'pg_catalog'::pg_catalog.regnamespace::pg_catalog.oid
    )
    select 'look-alike', pg_catalog.concat(o.kind, ' ', o.object), 'exists', 'yes'
      from outsiders o
";
