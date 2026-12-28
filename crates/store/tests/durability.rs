//! A write that has returned is on disk, whatever the session's `synchronous_commit` says.

#[path = "common/ledger.rs"]
mod books;
mod common;

use books::cents;
use common::{DAY, check_in, migrate, run, session};
use geekofio_store::ledger;
use sqlx::PgPool;

/// Records the setting each insert commits under.
const WATCH: &str = "
    create table public.seen (id serial, name text, setting text, source text, level text);
    grant insert on public.seen to public;
    grant usage on public.seen_id_seq to public;
    create function public.note() returns trigger language plpgsql as $$
    begin
        insert into public.seen (name, setting, source, level)
        select tg_table_name, pg_catalog.current_setting('synchronous_commit'), s.source,
               pg_catalog.current_setting('transaction_isolation')
          from pg_catalog.pg_settings s where s.name = 'synchronous_commit';
        return new;
    end $$;
    create trigger note after insert on geekofio.steward_check_in
      for each row execute function public.note();
    create trigger note after insert on geekofio.ledger_account
      for each row execute function public.note();
    create trigger note after insert on geekofio.ledger_transaction
      for each row execute function public.note()
";

/// Every write the lease and the ledger make, and the table each inserts into.
async fn write_everything(pool: &PgPool) -> [&'static str; 8] {
    check_in(pool, DAY).await;
    ledger::open_account(pool, "root", None).await.unwrap();
    ledger::open_account(pool, "a", Some("root")).await.unwrap();
    ledger::fund(pool, "root", cents(100), "month")
        .await
        .unwrap();
    ledger::delegate(pool, "root", "a", cents(10), "task")
        .await
        .unwrap();
    ledger::give_back(pool, "a", "root", cents(1), "unused")
        .await
        .unwrap();
    ledger::record_cost(pool, "a", cents(2), "model")
        .await
        .unwrap();
    ledger::record_simulated_pay(pool, "a", cents(3), "pay")
        .await
        .unwrap();
    [
        "steward_check_in",
        "ledger_account",
        "ledger_account",
        "ledger_transaction",
        "ledger_transaction",
        "ledger_transaction",
        "ledger_transaction",
        "ledger_transaction",
    ]
}

/// What the writes of a session set up by `setup` committed under.
async fn settings(pool: PgPool, setup: &'static str, expected: &str) {
    migrate(&pool).await;
    run(&pool, WATCH).await;
    let writer = session(&pool, setup).await;
    let before: String = sqlx::query_scalar("show synchronous_commit")
        .fetch_one(&writer)
        .await
        .unwrap();

    let tables = write_everything(&writer).await;

    let seen: Vec<(String, String, String, String)> =
        sqlx::query_as("select name, setting, source, level from public.seen order by id")
            .fetch_all(&pool)
            .await
            .unwrap();
    // A value from the session outranks the configuration files, so a reload cannot move it.
    let wanted = tables.map(|table| {
        let [table, setting, source, level] =
            [table, expected, "session", "read committed"].map(str::to_owned);
        (table, setting, source, level)
    });
    // The system accounts predate the triggers, so these rows are the writes above.
    assert_eq!(seen, wanted);
    // Nothing outlasts the transaction on the pool's connection.
    let after: String = sqlx::query_scalar("show synchronous_commit")
        .fetch_one(&writer)
        .await
        .unwrap();
    assert_eq!(after, before);
}

#[sqlx::test(migrations = false)]
async fn writes_wait_for_the_disk_when_the_session_would_not(pool: PgPool) {
    settings(pool, "set synchronous_commit = off", "on").await;
}

#[sqlx::test(migrations = false)]
async fn writes_pin_a_setting_that_was_already_durable(pool: PgPool) {
    settings(pool, "select 1", "on").await;
}

#[sqlx::test(migrations = false)]
async fn writes_run_at_read_committed_in_a_serializable_session(pool: PgPool) {
    settings(
        pool,
        "set default_transaction_isolation = serializable",
        "on",
    )
    .await;
}

#[sqlx::test(migrations = false)]
async fn writes_keep_a_setting_that_waits_for_less_than_a_replica(pool: PgPool) {
    settings(pool, "set synchronous_commit = local", "local").await;
}

#[sqlx::test(migrations = false)]
async fn writes_keep_a_setting_that_waits_for_more(pool: PgPool) {
    settings(
        pool,
        "set synchronous_commit = remote_apply",
        "remote_apply",
    )
    .await;
}

/// Records the setting each schema change of a migration runs under.
const WATCH_MIGRATION: &str = "
    create table public.seen (setting text, source text);
    create function public.note_ddl() returns event_trigger language plpgsql as $$
    begin
        insert into public.seen
        select pg_catalog.current_setting('synchronous_commit'), s.source
          from pg_catalog.pg_settings s where s.name = 'synchronous_commit';
    end $$;
    create event trigger note on ddl_command_end execute function public.note_ddl()
";

/// The settings a migration run by a session set up by `setup` committed under.
async fn migration_settings(pool: PgPool, setup: &'static str) -> Vec<(String, String)> {
    run(&pool, WATCH_MIGRATION).await;
    migrate(&session(&pool, setup).await).await;
    sqlx::query_as("select distinct setting, source from public.seen")
        .fetch_all(&pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_migration_waits_for_the_disk_when_the_session_would_not(pool: PgPool) {
    let seen = migration_settings(pool, "set synchronous_commit = off").await;
    assert_eq!(seen, [("on".to_owned(), "session".to_owned())]);
}

#[sqlx::test(migrations = false)]
async fn a_migration_keeps_a_setting_that_waits_for_more(pool: PgPool) {
    let seen = migration_settings(pool, "set synchronous_commit = remote_apply").await;
    assert_eq!(seen, [("remote_apply".to_owned(), "session".to_owned())]);
}

#[sqlx::test(migrations = false)]
async fn a_migration_pins_a_setting_that_was_already_durable(pool: PgPool) {
    let seen = migration_settings(pool, "select 1").await;
    assert_eq!(seen, [("on".to_owned(), "session".to_owned())]);
}
