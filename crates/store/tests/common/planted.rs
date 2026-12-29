//! Look-alikes in `public` of what the store's SQL names. Every function, operator and
//! aggregate raises and counts the call, and every type and table rejects any use.

/// Grants for the migrations' revoke loops to take back.
pub const OPEN_DEFAULTS: &str = "
    alter default privileges grant all on schemas to public, pg_monitor;
    alter default privileges grant all on tables to public, pg_monitor;
    alter default privileges grant all on sequences to public, pg_monitor;
    alter default privileges grant all on functions to public, pg_monitor
";

/// A sequence keeps its count when the call's transaction rolls back.
pub const CALLED: &str = "select is_called from public.planted_calls";

// No `public.trigger`: migrations 0003 and 0004 write `returns trigger` unqualified.
pub const PLANTED: &str = "
    create sequence public.planted_calls;
    grant usage on sequence public.planted_calls to public;
    create function public.planted() returns boolean language plpgsql as
      $$ begin
           perform pg_catalog.nextval('public.planted_calls'::pg_catalog.regclass);
           raise exception 'a planted name was used';
         end $$;

    create function public.now() returns timestamptz language sql as
      $$ select case when public.planted() then pg_catalog.now() end $$;
    create function public.clock_timestamp() returns timestamptz language sql as
      $$ select case when public.planted() then pg_catalog.now() end $$;
    create function public.current_database() returns name language sql as
      $$ select case when public.planted() then ''::name end $$;
    create function public.current_setting(text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.set_config(text, text, boolean) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.pg_advisory_lock(bigint) returns void language plpgsql as
      $$ begin perform public.planted(); end $$;
    create function public.pg_advisory_unlock(bigint) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.pg_advisory_xact_lock(bigint) returns void language plpgsql as
      $$ begin perform public.planted(); end $$;
    create function public.hashtextextended(text, integer) returns bigint language sql as
      $$ select public.planted()::integer::bigint $$;

    create function public.quote_ident(name) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.quote_ident(text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.format(text, text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.format(text, text, text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.format(text, name, text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.format(text, oid) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.format(text, regprocedure) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.aclexplode(
        aclitem[], out grantor oid, out grantee oid,
        out privilege_type text, out is_grantable boolean)
      returns setof record language plpgsql as
      $$ begin perform public.planted(); end $$;
    create function public.pg_has_role(oid, oid, text) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.pg_has_role(name, text) returns boolean language sql as
      $$ select public.planted() $$;

    create function public.isfinite(timestamptz) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.date_trunc(text, timestamptz, text) returns timestamptz language sql as
      $$ select case when public.planted() then $2 end $$;
    create function public.extract(text, timestamptz) returns numeric language sql as
      $$ select public.planted()::integer::numeric $$;
    create function public.trunc(numeric) returns numeric language sql as
      $$ select public.planted()::integer::numeric $$;
    create function public.char_length(text) returns integer language sql as
      $$ select public.planted()::integer $$;
    create function public.octet_length(text) returns integer language sql as
      $$ select public.planted()::integer $$;
    create function public.octet_length(bytea) returns integer language sql as
      $$ select public.planted()::integer $$;
    create function public.cardinality(text[]) returns integer language sql as
      $$ select public.planted()::integer $$;
    create function public.array_ndims(text[]) returns integer language sql as
      $$ select public.planted()::integer $$;
    create function public.array_position(text[], text) returns integer language sql as
      $$ select public.planted()::integer $$;
    create function public.array_lower(text[], integer) returns integer language sql as
      $$ select public.planted()::integer $$;
    create function public.decode(text, text) returns bytea language sql as
      $$ select public.planted()::text::bytea $$;
    create function public.repeat(text, integer) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.starts_with(text, text) returns boolean language sql as
      $$ select public.planted() $$;

    create function public.compare(text, text) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(int4, int4) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(int8, int8) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(int8, int4) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(boolean, boolean) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(bytea, bytea) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(\"char\", \"char\") returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(name, text) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(name, name) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(oid, oid) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(oid, regclass) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(timestamptz, timestamptz) returns boolean language sql as
      $$ select public.planted() $$;

    create operator public.= (leftarg = text, rightarg = text, function = public.compare);
    create operator public.<> (leftarg = text, rightarg = text, function = public.compare);
    create operator public.= (leftarg = int4, rightarg = int4, function = public.compare);
    create operator public.< (leftarg = int4, rightarg = int4, function = public.compare);
    create operator public.> (leftarg = int4, rightarg = int4, function = public.compare);
    create operator public.<= (leftarg = int4, rightarg = int4, function = public.compare);
    create operator public.= (leftarg = int8, rightarg = int8, function = public.compare);
    create operator public.<> (leftarg = int8, rightarg = int8, function = public.compare);
    create operator public.< (leftarg = int8, rightarg = int8, function = public.compare);
    create operator public.> (leftarg = int8, rightarg = int8, function = public.compare);
    create operator public.>= (leftarg = int8, rightarg = int8, function = public.compare);
    create operator public.> (leftarg = int8, rightarg = int4, function = public.compare);
    create operator public.>= (leftarg = int8, rightarg = int4, function = public.compare);
    create operator public.= (leftarg = boolean, rightarg = boolean, function = public.compare);
    create operator public.= (leftarg = bytea, rightarg = bytea, function = public.compare);
    create operator public.= (leftarg = \"char\", rightarg = \"char\", function = public.compare);
    create operator public.= (leftarg = name, rightarg = text, function = public.compare);
    create operator public.= (leftarg = name, rightarg = name, function = public.compare);
    create operator public.= (leftarg = oid, rightarg = oid, function = public.compare);
    create operator public.<> (leftarg = oid, rightarg = oid, function = public.compare);
    create operator public.= (leftarg = oid, rightarg = regclass, function = public.compare);
    create operator public.= (
        leftarg = timestamptz, rightarg = timestamptz, function = public.compare);
    create operator public.< (
        leftarg = timestamptz, rightarg = timestamptz, function = public.compare);
    create operator public.> (
        leftarg = timestamptz, rightarg = timestamptz, function = public.compare);
    create operator public.>= (
        leftarg = timestamptz, rightarg = timestamptz, function = public.compare);
    create operator public.<= (leftarg = int8, rightarg = int8, function = public.compare);
    create operator public.<= (
        leftarg = timestamptz, rightarg = timestamptz, function = public.compare);

    create function public.later(timestamptz, interval) returns timestamptz language sql as
      $$ select case when public.planted() then $1 end $$;
    create operator public.+ (leftarg = timestamptz, rightarg = interval, function = public.later);
    create function public.join(text, text) returns text language sql as
      $$ select public.planted()::text $$;
    create operator public.|| (leftarg = text, rightarg = text, function = public.join);
    create function public.add(int4, int4) returns int4 language sql as
      $$ select public.planted()::integer $$;
    create operator public.+ (leftarg = int4, rightarg = int4, function = public.add);
    create function public.add(int8, int8) returns int8 language sql as
      $$ select public.planted()::integer::bigint $$;
    create operator public.+ (leftarg = int8, rightarg = int8, function = public.add);
    create operator public.- (leftarg = int8, rightarg = int8, function = public.add);
    create function public.times(numeric, numeric) returns numeric language sql as
      $$ select public.planted()::integer::numeric $$;
    create function public.times(numeric, int4) returns numeric language sql as
      $$ select public.planted()::integer::numeric $$;
    create operator public.* (leftarg = numeric, rightarg = numeric, function = public.times);
    create operator public.* (leftarg = numeric, rightarg = int4, function = public.times);

    create function public.both(boolean, boolean) returns boolean language sql as
      $$ select public.planted() $$;
    create aggregate public.bool_and(boolean) (sfunc = public.both, stype = boolean);
    create aggregate public.bool_or(boolean) (sfunc = public.both, stype = boolean);
    create aggregate public.sum(int8) (sfunc = public.add, stype = int8, initcond = '0');
    create aggregate public.count(int8) (sfunc = public.add, stype = int8, initcond = '0');
    create function public.count_one(int8) returns int8 language sql as
      $$ select public.planted()::integer::bigint $$;
    create aggregate public.count(*) (sfunc = public.count_one, stype = int8);

    create domain public.text as pg_catalog.text check (false);
    create domain public.bool as pg_catalog.bool check (false);
    create domain public.bytea as pg_catalog.bytea check (false);
    create domain public.json as pg_catalog.json check (false);
    create domain public.jsonb as pg_catalog.jsonb check (false);
    create domain public.int4 as pg_catalog.int4 check (false);
    create domain public.int8 as pg_catalog.int8 check (false);
    create domain public.numeric as pg_catalog.numeric check (false);
    create domain public.name as pg_catalog.name check (false);
    create domain public.interval as pg_catalog.interval check (false);
    create domain public.timestamptz as pg_catalog.timestamptz check (false);
    create domain public.record as pg_catalog.int4 check (false);
    create domain public.oid as pg_catalog.oid check (false);
    create domain public.regclass as pg_catalog.regclass check (false);
    create domain public.regprocedure as pg_catalog.regprocedure check (false);
    create table public.audit_entry (sequence bigint);
    create table public.pg_roles ();
    create table public.pg_class ();
    create table public.pg_namespace ();
    create table public.pg_proc ();
    grant execute on all functions in schema public to public
";
