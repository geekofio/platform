//! What could answer in place of something this release defines.

// Casts belong to no schema, so one between two built-in types answers inside every function.
// Only a superuser can add to `pg_catalog`. OIDs from 16384 up are made after the cluster was.
// The migration record's name is one other applications use, and is not matched.
pub(super) const LOOK_ALIKES: &str = "
    , our_types (oid) as (
        select y.oid from pg_catalog.pg_type y
          join ours o on o.oid operator(pg_catalog.=) y.typnamespace
    ), our_names (name) as (
        select c.relname
          from relations r
          join pg_catalog.pg_class c on c.oid operator(pg_catalog.=) r.oid
          join pg_catalog.pg_namespace n on n.oid operator(pg_catalog.=) c.relnamespace
         where n.nspname operator(pg_catalog.=) 'geekofio'
    ), pinned (name) as (
        select pg_catalog.btrim(u.part, ' \"')
          from functions f
          join pg_catalog.pg_proc q on q.oid operator(pg_catalog.=) f.oid
         cross join lateral pg_catalog.unnest(q.proconfig) s (entry)
         cross join lateral pg_catalog.unnest(pg_catalog.string_to_array(
                   pg_catalog.split_part(s.entry, '=', 2), ',')) u (part)
         where pg_catalog.starts_with(s.entry, 'search_path=')
    ), outsiders (kind, object) as (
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
                   select from our_names o where o.name operator(pg_catalog.=) c.relname)
         union all
        select 'type', pg_catalog.concat(
                   e.name, '.', pg_catalog.quote_ident(y.typname::pg_catalog.text))
          from elsewhere e
          join pg_catalog.pg_type y on y.typnamespace operator(pg_catalog.=) e.oid
         where y.typrelid operator(pg_catalog.=) 0::pg_catalog.oid
           and y.typelem operator(pg_catalog.=) 0::pg_catalog.oid
           and exists (
                   select from our_names o where o.name operator(pg_catalog.=) y.typname)
         union all
        select 'operator', x.identity
          from elsewhere e
          join pg_catalog.pg_operator p on p.oprnamespace operator(pg_catalog.=) e.oid
         cross join lateral pg_catalog.pg_identify_object(
                   'pg_catalog.pg_operator'::pg_catalog.regclass, p.oid, 0) x
         where exists (
                   select from our_types y
                    where y.oid operator(pg_catalog.=) any (
                              array[p.oprleft, p.oprright, p.oprresult]))
            or exists (
                   select from pinned s
                    where s.name operator(pg_catalog.=) pg_catalog.btrim(e.name, '\"'))
         union all
        select 'cast', x.identity
          from pg_catalog.pg_cast c
         cross join lateral pg_catalog.pg_identify_object(
                   'pg_catalog.pg_cast'::pg_catalog.regclass, c.oid, 0) x
         where c.oid operator(pg_catalog.>=) 16384::pg_catalog.oid
           and (c.castsource operator(pg_catalog.<) 16384::pg_catalog.oid
                    and c.casttarget operator(pg_catalog.<) 16384::pg_catalog.oid
                or exists (
                       select from our_types y
                        where y.oid operator(pg_catalog.=) any (
                                  array[c.castsource, c.casttarget])))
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
