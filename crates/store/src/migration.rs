//! Creates the store's schema on a connection that trusts no name it did not get from
//! PostgreSQL itself.

use sqlx::migrate::{Migrate, MigrateError};
use sqlx::{Connection, PgConnection, PgPool};

use crate::{StoreError, durable};

// Holds sqlx's record of what has been applied. It exists before 0001 runs.
const RECORD: &str = "geekofio_migrations._sqlx_migrations";

// sqlx leaves `now()`, `=` and the advisory-lock functions unqualified. `pg_temp` is named
// so that temporary tables and types are searched last, not first.
const PATH: &str = "set search_path = pg_catalog, pg_temp";

// Whatever another role made, or can still add to, could run as whoever migrates.
const DISTRUST: &str = "
    with space as (
        select n.oid, n.nspowner, n.nspacl from pg_catalog.pg_namespace n
         where n.nspname operator(pg_catalog.=) 'geekofio_migrations'
    ), record as (
        select c.oid, c.relowner, c.relacl from pg_catalog.pg_class c, space s
         where c.relnamespace operator(pg_catalog.=) s.oid
           and c.relname operator(pg_catalog.=) '_sqlx_migrations'
    ), me as (
        select r.oid from pg_catalog.pg_roles r
         where r.rolname operator(pg_catalog.=) current_user
    )
    select case
        when current_user operator(pg_catalog.=) 'geekofio_gateway'
            then 'geekofio_gateway must not own it'
        when exists (select from space s, me where s.nspowner operator(pg_catalog.<>) me.oid)
            then (select pg_catalog.format(
                'role %I owns its schema; run migrate as that role, or drop '
                'geekofio_migrations if that was a failed first run',
                pg_catalog.pg_get_userbyid(s.nspowner)) from space s)
        when exists (
            select from space s cross join lateral pg_catalog.aclexplode(s.nspacl) a
             where a.grantee operator(pg_catalog.<>) s.nspowner
               and a.privilege_type operator(pg_catalog.=) 'CREATE')
            then 'another role can create objects in its schema'
        when exists (select from record t, me where t.relowner operator(pg_catalog.<>) me.oid)
            then (select pg_catalog.format(
                'role %I owns its table; run migrate as that role, or drop '
                'geekofio_migrations if that was a failed first run',
                pg_catalog.pg_get_userbyid(t.relowner)) from record t)
        when exists (
            select from (
                select t.relacl as acl, t.relowner as owner from record t
                 union all
                select c.attacl, t.relowner from pg_catalog.pg_attribute c, record t
                 where c.attrelid operator(pg_catalog.=) t.oid
            ) held cross join lateral pg_catalog.aclexplode(held.acl) a
             where a.grantee operator(pg_catalog.<>) held.owner
               and a.privilege_type operator(pg_catalog.<>) 'SELECT')
            then 'another role can change its table'
        when exists (
            select from pg_catalog.pg_trigger g, record t
             where g.tgrelid operator(pg_catalog.=) t.oid)
            then 'its table has a trigger'
        when exists (
            select from pg_catalog.pg_rewrite w, record t
             where w.ev_class operator(pg_catalog.=) t.oid)
            then 'its table has a rule'
    end
";

const SCHEMA: &str = "create schema if not exists geekofio_migrations";

// Default privileges can hand a new schema or table to any role, so take back every grant.
const REVOKE: &str = "
    do $$
    declare
        target pg_catalog.text;
        grantee pg_catalog.text;
    begin
        for target, grantee in
            select granted.target,
                   coalesce(pg_catalog.quote_ident(r.rolname::pg_catalog.text), 'public')
              from (
                  select 'schema geekofio_migrations'::pg_catalog.text as target,
                         nspacl as acl, nspowner as owner
                    from pg_catalog.pg_namespace
                   where nspname operator(pg_catalog.=) 'geekofio_migrations'
                  union all
                  select 'table geekofio_migrations._sqlx_migrations', relacl, relowner
                    from pg_catalog.pg_class
                   where oid operator(pg_catalog.=)
                             'geekofio_migrations._sqlx_migrations'
                                 ::pg_catalog.regclass::pg_catalog.oid
                  union all
                  -- Revoking on the table takes its column grants too.
                  select 'table geekofio_migrations._sqlx_migrations', a.attacl, c.relowner
                    from pg_catalog.pg_attribute a
                    join pg_catalog.pg_class c on c.oid operator(pg_catalog.=) a.attrelid
                   where c.oid operator(pg_catalog.=)
                             'geekofio_migrations._sqlx_migrations'
                                 ::pg_catalog.regclass::pg_catalog.oid
              ) granted
             cross join lateral pg_catalog.aclexplode(granted.acl) a
              left join pg_catalog.pg_roles r on r.oid operator(pg_catalog.=) a.grantee
             where a.grantee operator(pg_catalog.<>) granted.owner
        loop
            execute pg_catalog.format('revoke all on %s from %s', target, grantee);
        end loop;
    end
    $$
";

// An earlier build kept the record in `public`, and left no row here.
const UNRECORDED: &str = "
    select exists (
            select from pg_catalog.pg_namespace n
             where n.nspname operator(pg_catalog.=) 'geekofio')
       and not exists (select from geekofio_migrations._sqlx_migrations)
";

// Any role that can connect can hold the lock, so the wait for it has an end.
const PATIENCE: &str = "set lock_timeout = '30s'";
const LOCK_NOT_AVAILABLE: &str = "55P03";

// Under a stricter level the second look reuses the first one's snapshot of the catalogs.
const ISOLATION: &str = "set default_transaction_isolation = 'read committed'";

/// Creates the roles, tables and grants. Run it as the database's owner, with the right
/// to create roles, and always as the same role: the first to run it owns the record. After a
/// failed first run by another role, drop `geekofio_migrations`.
/// Superusers and members of `pg_write_all_data` can write the record and are trusted.
pub async fn migrate(pool: &PgPool) -> Result<(), StoreError> {
    // Detached, so that the settings made here never reach another caller of the pool.
    let mut connection = pool.acquire().await?.detach();
    sqlx::query(PATH).execute(&mut connection).await?;
    sqlx::query(ISOLATION).execute(&mut connection).await?;
    durable::session(&mut connection).await?;
    sqlx::query(PATIENCE).execute(&mut connection).await?;
    // Held until the connection closes, so two runs cannot set up the record at once.
    connection.lock().await.map_err(busy)?;
    prepare(&mut connection).await?;

    let mut migrator = sqlx::migrate!();
    migrator.dangerous_set_table_name(RECORD);
    migrator.set_locking(false);
    migrator.run(&mut connection).await?;
    connection.close().await?;
    Ok(())
}

/// Refuses a record that another role could have touched, and otherwise makes sure that it
/// exists and that only its owner can use it.
async fn prepare(connection: &mut PgConnection) -> Result<(), StoreError> {
    let mut transaction = connection.begin().await?;
    refuse_distrusted(&mut transaction).await?;
    sqlx::query(SCHEMA).execute(&mut *transaction).await?;
    transaction.ensure_migrations_table(RECORD).await?;
    sqlx::query(REVOKE).execute(&mut *transaction).await?;
    // Another role can make the schema between the first look and `create ... if not exists`.
    refuse_distrusted(&mut transaction).await?;
    let unrecorded: bool = sqlx::query_scalar(UNRECORDED)
        .fetch_one(&mut *transaction)
        .await?;
    if unrecorded {
        return Err(StoreError::MigrationUnrecorded);
    }
    transaction.commit().await?;
    Ok(())
}

fn busy(error: MigrateError) -> StoreError {
    match &error {
        MigrateError::Execute(sqlx::Error::Database(refusal))
            if refusal.code().as_deref() == Some(LOCK_NOT_AVAILABLE) =>
        {
            StoreError::MigrationBusy
        }
        _ => error.into(),
    }
}

async fn refuse_distrusted(connection: &mut PgConnection) -> Result<(), StoreError> {
    let distrust: Option<String> = sqlx::query_scalar(DISTRUST).fetch_one(connection).await?;
    distrust.map_or(Ok(()), |reason| Err(StoreError::MigrationRecord(reason)))
}
