//! Each query returns `kind, object, property, value`. `$1` is the role that ran the migrations,
//! written `(migrator)` so that its name, which each deployment picks, is not compared.

/// The owner of the migration record, unless that is one of the three roles.
pub(super) const MIGRATOR: &str = "
    select c.relowner
      from pg_catalog.pg_class c
      join pg_catalog.pg_namespace n on n.oid operator(pg_catalog.=) c.relnamespace
      join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) c.relowner
     where n.nspname operator(pg_catalog.=) 'geekofio_migrations'
       and c.relname operator(pg_catalog.=) '_sqlx_migrations'
       and r.rolname operator(pg_catalog.<>) all (array[
               'geekofio_gateway', 'geekofio_steward', 'geekofio_auditor'
           ]::pg_catalog.name[])
";

const PREFIX: &str = "
    with named (oid, name) as (
        select r.oid,
               case when r.oid operator(pg_catalog.=) $1 then '(migrator)'
                    else pg_catalog.quote_ident(r.rolname::pg_catalog.text) end
          from pg_catalog.pg_roles r
         union all
        select 0::pg_catalog.oid, 'PUBLIC'
    ), ours (oid, name) as (
        select n.oid, pg_catalog.quote_ident(n.nspname::pg_catalog.text)
          from pg_catalog.pg_namespace n
         where n.nspname operator(pg_catalog.=) any (array[
                   'geekofio', 'geekofio_migrations']::pg_catalog.name[])
    ), relations (oid, name, kind, owner) as (
        select c.oid,
               pg_catalog.concat(o.name, '.', pg_catalog.quote_ident(c.relname::pg_catalog.text)),
               case c.relkind
                    when 'r'::pg_catalog.\"char\" then 'table'
                    when 'S'::pg_catalog.\"char\" then 'sequence'
                    when 'v'::pg_catalog.\"char\" then 'view'
                    when 'm'::pg_catalog.\"char\" then 'materialized view'
                    when 'f'::pg_catalog.\"char\" then 'foreign table'
                    when 'p'::pg_catalog.\"char\" then 'partitioned table'
                    else 'composite type' end,
               c.relowner
          from pg_catalog.pg_class c
          join ours o on o.oid operator(pg_catalog.=) c.relnamespace
         where c.relkind operator(pg_catalog.<>) all (array['i', 'I']::pg_catalog.\"char\"[])
    ), functions (oid, name) as (
        select p.oid,
               pg_catalog.concat(
                   o.name, '.', pg_catalog.quote_ident(p.proname::pg_catalog.text),
                   '(', pg_catalog.pg_get_function_identity_arguments(p.oid), ')')
          from pg_catalog.pg_proc p
          join ours o on o.oid operator(pg_catalog.=) p.pronamespace
    ), three (oid, name) as (
        select r.oid, r.rolname::pg_catalog.text
          from pg_catalog.pg_roles r
         where r.rolname operator(pg_catalog.=) any (array[
                   'geekofio_gateway', 'geekofio_steward', 'geekofio_auditor'
               ]::pg_catalog.name[])
    ), this (oid) as (
        select d.oid from pg_catalog.pg_database d
         where d.datname operator(pg_catalog.=) pg_catalog.current_database()
    ), elsewhere (oid, name) as (
        select n.oid, pg_catalog.quote_ident(n.nspname::pg_catalog.text)
          from pg_catalog.pg_namespace n
         where not exists (select from ours o where o.oid operator(pg_catalog.=) n.oid)
           and n.nspname operator(pg_catalog.<>) all (array[
                   'pg_catalog', 'information_schema']::pg_catalog.name[])
           and not pg_catalog.starts_with(n.nspname::pg_catalog.text, 'pg_temp')
           and not pg_catalog.starts_with(n.nspname::pg_catalog.text, 'pg_toast')
    )
";

const SCHEMAS: &str = "
    select 'schema', o.name, 'owner', a.name
      from ours o
      join pg_catalog.pg_namespace n on n.oid operator(pg_catalog.=) o.oid
      join named a on a.oid operator(pg_catalog.=) n.nspowner
";

const RELATIONS: &str = "
    select r.kind, r.name, v.property, v.value
      from relations r
      join pg_catalog.pg_class c on c.oid operator(pg_catalog.=) r.oid
      join named a on a.oid operator(pg_catalog.=) r.owner
      left join pg_catalog.pg_sequence s on s.seqrelid operator(pg_catalog.=) r.oid
     cross join lateral (values
         ('owner', a.name),
         ('persistence', case c.relpersistence
              when 'p'::pg_catalog.\"char\" then 'logged'
              when 'u'::pg_catalog.\"char\" then 'unlogged'
              else 'temporary' end),
         ('row security', pg_catalog.concat(
              case when c.relrowsecurity then 'enabled' else 'off' end,
              case when c.relforcerowsecurity then ', forced on the owner' end)),
         ('options', coalesce(pg_catalog.array_to_string(c.reloptions, ', '), 'none')),
         ('parameters', case when s.seqrelid is not null then pg_catalog.concat(
              pg_catalog.format_type(s.seqtypid, null), ' start ', s.seqstart,
              ' increment ', s.seqincrement, ' from ', s.seqmin, ' to ', s.seqmax,
              ' cache ', s.seqcache, case when s.seqcycle then ' cycle' else ' no cycle' end) end),
         ('definition', case when c.relkind operator(pg_catalog.=) any (
              array['v', 'm']::pg_catalog.\"char\"[]) then pg_catalog.pg_get_viewdef(c.oid) end)
     ) v (property, value)
     where v.value is not null
";

const COLUMNS: &str = "
    select 'column',
           pg_catalog.concat(r.name, '.', pg_catalog.quote_ident(a.attname::pg_catalog.text)),
           'definition',
           pg_catalog.concat(
               pg_catalog.format_type(a.atttypid, a.atttypmod),
               case when a.attcollation operator(pg_catalog.<>) t.typcollation
                    then pg_catalog.concat(' collate ', a.attcollation::pg_catalog.regcollation) end,
               case when a.attnotnull then ' not null' end,
               case when a.attgenerated operator(pg_catalog.<>) ''::pg_catalog.\"char\"
                    then pg_catalog.concat(
                        ' generated ', a.attgenerated, ' as ',
                        pg_catalog.pg_get_expr(d.adbin, d.adrelid))
                    else ' default ' operator(pg_catalog.||)
                        pg_catalog.pg_get_expr(d.adbin, d.adrelid) end,
               case a.attidentity
                    when 'a'::pg_catalog.\"char\" then ' identity always'
                    when 'd'::pg_catalog.\"char\" then ' identity by default' end,
               ' statistics ' operator(pg_catalog.||)
                   nullif(a.attstattarget::pg_catalog.int4, -1)::pg_catalog.text)
      from relations r
      join pg_catalog.pg_attribute a on a.attrelid operator(pg_catalog.=) r.oid
      join pg_catalog.pg_type t on t.oid operator(pg_catalog.=) a.atttypid
      left join pg_catalog.pg_attrdef d
        on d.adrelid operator(pg_catalog.=) a.attrelid
       and d.adnum operator(pg_catalog.=) a.attnum
     where a.attnum operator(pg_catalog.>) 0::pg_catalog.int2
       and not a.attisdropped
       and r.kind operator(pg_catalog.<>) 'sequence'
";

const CONSTRAINTS: &str = "
    select 'constraint',
           pg_catalog.concat(pg_catalog.quote_ident(k.conname::pg_catalog.text), ' on ', r.name),
           'definition', pg_catalog.pg_get_constraintdef(k.oid)
      from relations r
      join pg_catalog.pg_constraint k on k.conrelid operator(pg_catalog.=) r.oid
";

const INDEXES: &str = "
    select 'index',
           pg_catalog.concat(o.name, '.', pg_catalog.quote_ident(c.relname::pg_catalog.text)),
           v.property, v.value
      from pg_catalog.pg_index i
      join pg_catalog.pg_class c on c.oid operator(pg_catalog.=) i.indexrelid
      join ours o on o.oid operator(pg_catalog.=) c.relnamespace
     cross join lateral (values
         ('definition', pg_catalog.pg_get_indexdef(i.indexrelid)),
         ('state', pg_catalog.concat_ws(', ',
              case when i.indisvalid then 'valid' else 'invalid' end,
              case when i.indisready then 'ready' else 'not ready' end,
              case when i.indislive then 'live' else 'dead' end,
              case when i.indimmediate then 'immediate' else 'deferred' end,
              case when i.indisreplident then 'replica identity' end))
     ) v (property, value)
";

const TRIGGERS: &str = "
    select 'trigger',
           pg_catalog.concat(pg_catalog.quote_ident(t.tgname::pg_catalog.text), ' on ', r.name),
           v.property, v.value
      from relations r
      join pg_catalog.pg_trigger t on t.tgrelid operator(pg_catalog.=) r.oid
     cross join lateral (values
         ('state', case t.tgenabled
              when 'O'::pg_catalog.\"char\" then 'origin'
              when 'R'::pg_catalog.\"char\" then 'replica'
              when 'A'::pg_catalog.\"char\" then 'always'
              else 'disabled' end),
         ('definition', pg_catalog.pg_get_triggerdef(t.oid))
     ) v (property, value)
     where not t.tgisinternal
";

// An internal trigger's name holds an OID, so it is named by its constraint and function.
const INTERNAL_TRIGGERS: &str = "
    select 'constraint trigger',
           pg_catalog.concat(
               pg_catalog.quote_ident(k.conname::pg_catalog.text), ' running ',
               p.proname, ' on ', r.name),
           v.property, v.value
      from relations r
      join pg_catalog.pg_trigger t on t.tgrelid operator(pg_catalog.=) r.oid
      join pg_catalog.pg_proc p on p.oid operator(pg_catalog.=) t.tgfoid
      left join pg_catalog.pg_constraint k on k.oid operator(pg_catalog.=) t.tgconstraint
     cross join lateral (values
         ('state', case t.tgenabled
              when 'O'::pg_catalog.\"char\" then 'origin'
              when 'R'::pg_catalog.\"char\" then 'replica'
              when 'A'::pg_catalog.\"char\" then 'always'
              else 'disabled' end),
         ('definition', pg_catalog.concat(
              'events ', t.tgtype,
              case when t.tgdeferrable then ' deferrable' end,
              case when t.tginitdeferred then ' initially deferred' end))
     ) v (property, value)
     where t.tgisinternal
";

const RULES: &str = "
    select 'rule',
           pg_catalog.concat(pg_catalog.quote_ident(w.rulename::pg_catalog.text), ' on ', r.name),
           v.property, v.value
      from relations r
      join pg_catalog.pg_rewrite w on w.ev_class operator(pg_catalog.=) r.oid
     cross join lateral (values
         ('state', w.ev_enabled::pg_catalog.text),
         ('definition', pg_catalog.pg_get_ruledef(w.oid))
     ) v (property, value)
";

const POLICIES: &str = "
    select 'policy',
           pg_catalog.concat(pg_catalog.quote_ident(p.polname::pg_catalog.text), ' on ', r.name),
           'definition',
           pg_catalog.concat(
               case when p.polpermissive then 'permissive' else 'restrictive' end,
               ' for ', p.polcmd,
               ' to ', (select pg_catalog.string_agg(a.name, ', ' order by a.name)
                          from named a
                         where a.oid operator(pg_catalog.=) any (p.polroles)),
               ' using ' operator(pg_catalog.||) pg_catalog.pg_get_expr(p.polqual, p.polrelid),
               ' with check ' operator(pg_catalog.||)
                   pg_catalog.pg_get_expr(p.polwithcheck, p.polrelid))
      from relations r
      join pg_catalog.pg_policy p on p.polrelid operator(pg_catalog.=) r.oid
";

const INHERITANCE: &str = "
    select 'inheritance',
           pg_catalog.concat(
               i.inhrelid::pg_catalog.regclass, ' from ', i.inhparent::pg_catalog.regclass),
           'exists', 'yes'
      from pg_catalog.pg_inherits i
     where exists (
               select from relations r
                where r.oid operator(pg_catalog.=) i.inhrelid
                   or r.oid operator(pg_catalog.=) i.inhparent)
";

const FUNCTIONS: &str = "
    select 'function', f.name, v.property, v.value
      from functions f
      join pg_catalog.pg_proc p on p.oid operator(pg_catalog.=) f.oid
      join pg_catalog.pg_language l on l.oid operator(pg_catalog.=) p.prolang
      join named a on a.oid operator(pg_catalog.=) p.proowner
     cross join lateral (values
         ('owner', a.name),
         ('source', pg_catalog.encode(pg_catalog.sha256(pg_catalog.convert_to(
              pg_catalog.concat(p.prosrc, p.probin, pg_catalog.pg_get_function_sqlbody(p.oid)),
              'UTF8')), 'hex')),
         ('security', case when p.prosecdef then 'definer' else 'invoker' end),
         ('settings', coalesce(pg_catalog.array_to_string(p.proconfig, '; '), 'none')),
         ('signature', pg_catalog.concat(
              'kind ', p.prokind, ' (', pg_catalog.pg_get_function_arguments(p.oid),
              ') returns ', pg_catalog.pg_get_function_result(p.oid),
              ' language ', l.lanname, ' volatility ', p.provolatile,
              ' parallel ', p.proparallel,
              case when p.proisstrict then ' strict' end,
              case when p.proleakproof then ' leakproof' end))
     ) v (property, value)
";

// Relations and functions are read above. This takes whatever else the schemas hold.
const OTHER_OBJECTS: &str = "
    select 'object', pg_catalog.concat(x.type, ' ', x.identity), 'exists', 'yes'
      from pg_catalog.pg_depend d
      join ours o on o.oid operator(pg_catalog.=) d.refobjid
     cross join lateral pg_catalog.pg_identify_object(d.classid, d.objid, d.objsubid) x
     where d.refclassid operator(pg_catalog.=) 'pg_catalog.pg_namespace'::pg_catalog.regclass
       and d.classid operator(pg_catalog.<>) 'pg_catalog.pg_class'::pg_catalog.regclass
       and d.classid operator(pg_catalog.<>) 'pg_catalog.pg_proc'::pg_catalog.regclass
       and d.classid operator(pg_catalog.<>) 'pg_catalog.pg_default_acl'::pg_catalog.regclass
";

// A null ACL stands for the default, which lets PUBLIC execute a function.
const GRANTS: &str = "
    , held (target, acl, owner, only_ours) as (
        select pg_catalog.concat('schema ', o.name),
               coalesce(n.nspacl, pg_catalog.acldefault('n', n.nspowner)), n.nspowner, false
          from ours o
          join pg_catalog.pg_namespace n on n.oid operator(pg_catalog.=) o.oid
         union all
        select pg_catalog.concat(r.kind, ' ', r.name),
               coalesce(c.relacl, pg_catalog.acldefault(
                   case when r.kind operator(pg_catalog.=) 'sequence' then 's' else 'r' end
                       ::pg_catalog.\"char\", r.owner)),
               r.owner, false
          from relations r
          join pg_catalog.pg_class c on c.oid operator(pg_catalog.=) r.oid
         union all
        select pg_catalog.concat(
                   'column ', r.name, '.', pg_catalog.quote_ident(a.attname::pg_catalog.text)),
               a.attacl, r.owner, false
          from relations r
          join pg_catalog.pg_attribute a on a.attrelid operator(pg_catalog.=) r.oid
         where not a.attisdropped
         union all
        select pg_catalog.concat('function ', f.name),
               coalesce(p.proacl, pg_catalog.acldefault('f', p.proowner)), p.proowner, false
          from functions f
          join pg_catalog.pg_proc p on p.oid operator(pg_catalog.=) f.oid
         union all
        -- Only what the three roles hold: who else may connect is the deployment's choice.
        select 'this database', d.datacl, d.datdba, true
          from this t
          join pg_catalog.pg_database d on d.oid operator(pg_catalog.=) t.oid
         union all
        select pg_catalog.concat('parameter ', p.parname), p.paracl, 0::pg_catalog.oid, true
          from pg_catalog.pg_parameter_acl p
    ), granted (target, privilege, grantee, grantable) as (
        select h.target, x.privilege_type, x.grantee, x.is_grantable
          from held h
         cross join lateral pg_catalog.aclexplode(h.acl) x
         where x.grantee operator(pg_catalog.<>) h.owner
           and (not h.only_ours
                or x.grantee operator(pg_catalog.=) 0::pg_catalog.oid
                   and h.target operator(pg_catalog.<>) 'this database'
                or exists (select from three t where t.oid operator(pg_catalog.=) x.grantee))
         union all
        -- Whoever can create in a schema can plant a look-alike there.
        select pg_catalog.concat('schema ', e.name), x.privilege_type, x.grantee, x.is_grantable
          from elsewhere e
          join pg_catalog.pg_namespace n on n.oid operator(pg_catalog.=) e.oid
         cross join lateral pg_catalog.aclexplode(n.nspacl) x
         where x.privilege_type operator(pg_catalog.=) 'CREATE'
           and (x.grantee operator(pg_catalog.=) 0::pg_catalog.oid
                or exists (select from three t where t.oid operator(pg_catalog.=) x.grantee))
    )
    select 'grant',
           pg_catalog.concat(g.privilege, ' on ', g.target, ' to ', a.name),
           'granted',
           case when pg_catalog.bool_or(g.grantable) then 'with grant option' else 'yes' end
      from granted g
      join named a on a.oid operator(pg_catalog.=) g.grantee
     group by g.privilege, g.target, a.name
";

const DEFAULT_PRIVILEGES: &str = "
    select 'default privilege',
           pg_catalog.concat(
               x.privilege_type, ' on new objects of type ', d.defaclobjtype, ' made by ', m.name,
               ' in ', coalesce(
                   pg_catalog.quote_ident(n.nspname::pg_catalog.text), 'every schema'),
               ' to ', a.name),
           'granted', case when x.is_grantable then 'with grant option' else 'yes' end
      from pg_catalog.pg_default_acl d
      join named m on m.oid operator(pg_catalog.=) d.defaclrole
      left join pg_catalog.pg_namespace n on n.oid operator(pg_catalog.=) d.defaclnamespace
     cross join lateral pg_catalog.aclexplode(d.defaclacl) x
      join named a on a.oid operator(pg_catalog.=) x.grantee
";

const ROLES: &str = "
    select 'role', t.name, v.property, case when v.value then 'yes' else 'no' end
      from three t
      join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) t.oid
     cross join lateral (values
         ('login', r.rolcanlogin),
         ('superuser', r.rolsuper),
         ('createrole', r.rolcreaterole),
         ('createdb', r.rolcreatedb),
         ('replication', r.rolreplication),
         ('bypassrls', r.rolbypassrls),
         ('inherit', r.rolinherit)
     ) v (property, value)
";

const MEMBERSHIPS: &str = "
    select 'membership', pg_catalog.concat(t.name, ' in ', a.name), 'member', 'yes'
      from three t
      join pg_catalog.pg_auth_members m on m.member operator(pg_catalog.=) t.oid
      join named a on a.oid operator(pg_catalog.=) m.roleid
";

// Logins are each deployment's own, so only one that joins the gateway to the steward is listed.
const BOTH_SIDES: &str = "
    select 'shared login', a.name, 'holds', 'geekofio_gateway and geekofio_steward'
      from pg_catalog.pg_roles r
      join named a on a.oid operator(pg_catalog.=) r.oid
      join three g on g.name operator(pg_catalog.=) 'geekofio_gateway'
      join three s on s.name operator(pg_catalog.=) 'geekofio_steward'
     where not r.rolsuper
       and r.oid operator(pg_catalog.<>) $1
       -- One of the three in another of them is listed as a membership.
       and not exists (select from three t where t.oid operator(pg_catalog.=) r.oid)
       and (pg_catalog.pg_has_role(r.oid, g.oid, 'usage')
            or pg_catalog.pg_has_role(r.oid, g.oid, 'set'))
       and (pg_catalog.pg_has_role(r.oid, s.oid, 'usage')
            or pg_catalog.pg_has_role(r.oid, s.oid, 'set'))
";

const DATABASE_OWNER: &str = "
    select 'database', 'this database', 'owner', o.name
      from this t
      join pg_catalog.pg_database d on d.oid operator(pg_catalog.=) t.oid
      join three o on o.oid operator(pg_catalog.=) d.datdba
";

// A replica session skips foreign keys, and a path that names `pg_catalog` late lets another
// schema answer an unqualified name first.
const STORED_SETTINGS: &str = "
    select 'setting',
           pg_catalog.concat(
               p.name, ' for ', coalesce(a.name, 'every role'), ' in ',
               case when s.setdatabase operator(pg_catalog.=) 0::pg_catalog.oid
                    then 'every database' else 'this database' end),
           'value', p.value
      from pg_catalog.pg_db_role_setting s
     cross join lateral pg_catalog.unnest(s.setconfig) c (entry)
     cross join lateral (values (
         pg_catalog.split_part(c.entry, '=', 1),
         pg_catalog.substr(c.entry, pg_catalog.strpos(c.entry, '=') operator(pg_catalog.+) 1)
     )) p (name, value)
      left join named a
        on a.oid operator(pg_catalog.=) s.setrole
       and s.setrole operator(pg_catalog.<>) 0::pg_catalog.oid
     where (s.setdatabase operator(pg_catalog.=) 0::pg_catalog.oid
            or exists (select from this t where t.oid operator(pg_catalog.=) s.setdatabase))
       and (exists (select from three t where t.oid operator(pg_catalog.=) s.setrole)
            or p.name operator(pg_catalog.=) 'session_replication_role'
            or p.name operator(pg_catalog.=) 'search_path'
               and pg_catalog.array_position(array(
                       select pg_catalog.btrim(u.part, ' \"')
                         from pg_catalog.unnest(pg_catalog.string_to_array(p.value, ','))
                              with ordinality u (part, place)
                        order by u.place), 'pg_catalog') operator(pg_catalog.>) 1)
";

const EVENT_TRIGGERS: &str = "
    select 'event trigger', pg_catalog.quote_ident(e.evtname::pg_catalog.text),
           v.property, v.value
      from pg_catalog.pg_event_trigger e
      join named a on a.oid operator(pg_catalog.=) e.evtowner
     cross join lateral (values
         ('owner', a.name),
         ('state', e.evtenabled::pg_catalog.text),
         ('definition', pg_catalog.concat(
              'on ', e.evtevent, ' runs ', e.evtfoid::pg_catalog.regprocedure,
              ' for ', pg_catalog.array_to_string(e.evttags, ', ')))
     ) v (property, value)
";

// Casts belong to no schema, and only a superuser can add to `pg_catalog`. OIDs from 16384 up
// are made after the cluster was.
const LOOK_ALIKES: &str = "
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

pub(super) const ALL: [&str; 21] = [
    SCHEMAS,
    RELATIONS,
    COLUMNS,
    CONSTRAINTS,
    INDEXES,
    TRIGGERS,
    INTERNAL_TRIGGERS,
    RULES,
    POLICIES,
    INHERITANCE,
    FUNCTIONS,
    OTHER_OBJECTS,
    GRANTS,
    DEFAULT_PRIVILEGES,
    ROLES,
    MEMBERSHIPS,
    BOTH_SIDES,
    DATABASE_OWNER,
    STORED_SETTINGS,
    EVENT_TRIGGERS,
    LOOK_ALIKES,
];

pub(super) fn whole(query: &str) -> String {
    format!("{PREFIX}{query}")
}
