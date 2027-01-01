//! A write that has returned is on disk, whatever the session's `synchronous_commit` says.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::Duration;

use agent::{tomorrow, uid};
use books::{micros, register};
use common::any::agents;
use common::approval::{answer, claim, file, publish};
use common::audit::append;
use common::{DAY, backdate, check_in, migrate, run, session};
use geekofio_audit::Outcome;
use geekofio_store::action::{self, Caller, Key};
use geekofio_store::approval::{self, Claim};
use geekofio_store::charter::{self, Release};
use geekofio_store::kinds::{self, Kind};
use geekofio_store::pilot::{self, Confirmations};
use geekofio_store::reservation::{self, Charge, Token};
use geekofio_store::{audit, ledger, stop, text, transaction};
use sqlx::PgPool;

/// Records the setting each write commits under.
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
    create trigger note after insert on geekofio.action
      for each row execute function public.note();
    create trigger note after insert on geekofio.steward_check_in
      for each row execute function public.note();
    create trigger note after insert on geekofio.steward_stop
      for each row execute function public.note();
    create trigger note after insert on geekofio.steward_resume
      for each row execute function public.note();
    create trigger note after insert on geekofio.ledger_account
      for each row execute function public.note();
    create trigger note after insert on geekofio.ledger_transaction
      for each row execute function public.note();
    create trigger note after insert on geekofio.spending_cap
      for each row execute function public.note();
    create trigger note after insert on geekofio.agent
      for each row execute function public.note();
    create trigger note after insert on geekofio.agent_kind
      for each row execute function public.note();
    create trigger note after insert on geekofio.agent_kind_action
      for each row execute function public.note();
    create trigger note after insert on geekofio.agent_kind_approval
      for each row execute function public.note();
    create trigger note after insert on geekofio.agent_kind_retirement
      for each row execute function public.note();
    create trigger note after insert on geekofio.agent_activation
      for each row execute function public.note();
    create trigger note after insert on geekofio.agent_retirement
      for each row execute function public.note();
    create trigger note after insert on geekofio.approval_request
      for each row execute function public.note();
    create trigger note after insert on geekofio.approval_decision
      for each row execute function public.note();
    create trigger note after insert on geekofio.approval_use
      for each row execute function public.note();
    create trigger note after insert on geekofio.audit_entry
      for each row execute function public.note();
    create trigger note after insert on geekofio.model_reservation
      for each row execute function public.note();
    create trigger note after insert on geekofio.model_settlement
      for each row execute function public.note();
    create trigger note after insert on geekofio.model_excess
      for each row execute function public.note();
    create trigger note after insert on geekofio.model_close
      for each row execute function public.note();
    create trigger note after insert or delete on geekofio.kept_text
      for each row execute function public.note();
    create trigger note after insert on geekofio.pilot_end
      for each row execute function public.note();
    create trigger note after insert on geekofio.charter_in_force
      for each row execute function public.note()
";

/// Every write the store makes, and the table each changes. The ledger's agents, `root` and `a`,
/// are registered already.
async fn write_everything(pool: &PgPool) -> [&'static str; 48] {
    let (kept, _) = text::keep(pool, "x").await.unwrap();
    assert!(text::delete(pool, kept).await.unwrap());
    action::begin(pool, Caller::Agent("a"), &Key::new("k").unwrap(), &[0; 32])
        .await
        .unwrap();
    check_in(pool, DAY).await;
    ledger::fund(pool, "root", micros(100), "month", None)
        .await
        .unwrap();
    ledger::set_cap(pool, micros(100)).await.unwrap();
    ledger::delegate(pool, "root", "a", micros(10), "task", None)
        .await
        .unwrap();
    ledger::give_back(pool, "a", "root", micros(1), "unused", None)
        .await
        .unwrap();
    ledger::record_cost(pool, "a", micros(2), "model")
        .await
        .unwrap();
    ledger::record_simulated_pay(pool, "a", micros(3), "pay", None)
        .await
        .unwrap();
    let (boss, sub, expires) = (uid("boss"), uid("sub"), tomorrow());
    // A kind of its own, so that registering it is among the writes.
    let kind = Kind::new("lone", ["readTask"]).unwrap();
    geekofio_store::agents::create_root(pool, &uid("lone"), false, expires, &kind)
        .await
        .unwrap();
    agents::create_root(pool, &boss, false, expires)
        .await
        .unwrap();
    agents::propose_subordinate(pool, &boss, &sub, expires - Duration::from_secs(60))
        .await
        .unwrap();
    agents::activate(pool, &sub).await.unwrap();
    agents::retire(pool, &sub).await.unwrap();
    let action = publish();
    let id = file(pool, &action).await;
    answer(pool, id, true).await;
    let outcome = claim(pool, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    let id = stop::stop(pool, Some("drill")).await.unwrap().id;
    common::resume(pool, id, "drill").await.unwrap();
    run(pool, "set role geekofio_steward").await;
    let confirmed = Confirmations {
        legal_entity_exists: true,
        insured: true,
        may_lawfully_employ: true,
        results_published: true,
    };
    pilot::end(pool, confirmed).await.unwrap();
    let release = Release {
        version: "v1.2.3".to_owned(),
        commit: [1; 20],
        policies: [2; 32],
    };
    charter::adopt(pool, &release).await.unwrap();
    run(pool, "reset role").await;
    agents::retire(pool, &uid("lone")).await.unwrap();
    run(pool, "set role geekofio_steward").await;
    kinds::retire(pool, "lone").await.unwrap();
    run(pool, "reset role").await;
    // Logs the stop, the resume, the pilot's end, the adoption and the retirement ahead of
    // its own entry.
    append(pool).await;
    let held = reservation::reserve(pool, "a", Token([7; 16]), micros(2))
        .await
        .unwrap();
    let charge = Charge {
        micro_usd: 1,
        model: None,
        tokens: None,
    };
    reservation::settle(pool, held, &charge).await.unwrap();
    let more = Charge {
        micro_usd: 2,
        ..charge
    };
    reservation::record(pool, held, &more).await.unwrap();
    let dead = reservation::reserve(pool, "a", Token([8; 16]), micros(1))
        .await
        .unwrap();
    backdate(pool, dead.0, reservation::MIN_CLOSE_AGE * 2).await;
    reservation::close(pool, dead, "drill").await.unwrap();
    [
        "kept_text",
        "kept_text",
        "action",
        "steward_check_in",
        "ledger_transaction",
        "spending_cap",
        "ledger_transaction",
        "ledger_transaction",
        "ledger_transaction",
        "ledger_transaction",
        "agent_kind",
        "agent_kind_action",
        "ledger_account",
        "agent",
        "agent_kind_approval",
        "ledger_account",
        "agent",
        "ledger_account",
        "agent",
        "agent_activation",
        "agent_retirement",
        "approval_request",
        "approval_decision",
        "approval_use",
        "kept_text",
        "steward_stop",
        "kept_text",
        "steward_resume",
        "pilot_end",
        "charter_in_force",
        "agent_retirement",
        "agent_kind_retirement",
        // Two of these are the retired agents'.
        "audit_entry",
        "audit_entry",
        "audit_entry",
        "audit_entry",
        "audit_entry",
        "audit_entry",
        "audit_entry",
        "audit_entry",
        "model_reservation",
        // The cost is written while the settlement's insert is still running its triggers.
        "ledger_transaction",
        "model_settlement",
        "ledger_transaction",
        "model_excess",
        "model_reservation",
        // The settlement is written while the close's insert is still running its triggers.
        "model_settlement",
        "model_close",
    ]
}

/// The writes one caller's transaction can hold, after `write_everything`, and the tables they
/// insert into.
async fn write_together(pool: &PgPool) -> [&'static str; 18] {
    let (boss, held, expires) = (uid("boss"), uid("held"), tomorrow());
    agents::propose_subordinate(pool, &boss, &held, expires - Duration::from_secs(60))
        .await
        .unwrap();
    let action = publish();
    let id = file(pool, &action).await;
    answer(pool, id, true).await;

    let mut open = transaction(pool).await.unwrap();
    let outcome = approval::claim_in(&mut open, id, &action.proposal()).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    agents::activate_in(&mut open, &held).await.unwrap();
    agents::retire_in(&mut open, &held).await.unwrap();
    ledger::record_cost_in(&mut open, "a", micros(1), "model")
        .await
        .unwrap();
    ledger::fund_in(&mut open, "root", micros(1), "more", None)
        .await
        .unwrap();
    ledger::delegate_in(&mut open, "root", "a", micros(2), "task", None)
        .await
        .unwrap();
    ledger::give_back_in(&mut open, "a", "root", micros(1), "unused", None)
        .await
        .unwrap();
    ledger::record_simulated_pay_in(&mut open, "a", micros(1), "pay", None)
        .await
        .unwrap();
    approval::request_in(&mut open, &action.proposal(), DAY)
        .await
        .unwrap();
    let case = common::audit::case::Case::new(&["a"]);
    let request = common::audit::request(&case);
    audit::append_in(&mut open, &request, &Outcome::Done)
        .await
        .unwrap();
    text::keep_in(&mut open, "y").await.unwrap();
    let kind = Kind::new("drill", ["readTask"]).unwrap();
    kinds::propose_in(&mut open, &kind).await.unwrap();
    open.commit().await.unwrap();
    [
        "ledger_account",
        "agent",
        "approval_request",
        "approval_decision",
        "approval_use",
        "agent_activation",
        "agent_retirement",
        "ledger_transaction",
        "ledger_transaction",
        "ledger_transaction",
        "ledger_transaction",
        "ledger_transaction",
        "approval_request",
        // The retired agent's entry and then the one asked for.
        "audit_entry",
        "audit_entry",
        "kept_text",
        "agent_kind",
        "agent_kind_action",
    ]
}

/// What the writes of a session set up by `setup` committed under.
async fn settings(pool: PgPool, setup: &'static str, expected: &str) {
    migrate(&pool).await;
    common::any::seed(&pool).await;
    register(&pool, "root", None).await;
    register(&pool, "a", Some("root")).await;
    run(&pool, WATCH).await;
    let writer = session(&pool, setup).await;
    let before: String = sqlx::query_scalar("show synchronous_commit")
        .fetch_one(&writer)
        .await
        .unwrap();

    let mut tables = write_everything(&writer).await.to_vec();
    tables.extend(write_together(&writer).await);

    let seen: Vec<(String, String, String, String)> =
        sqlx::query_as("select name, setting, source, level from public.seen order by id")
            .fetch_all(&pool)
            .await
            .unwrap();
    // A value from the session outranks the configuration files, so a reload cannot move it.
    let wanted: Vec<_> = tables
        .into_iter()
        .map(|table| {
            let [table, setting, source, level] =
                [table, expected, "session", "read committed"].map(str::to_owned);
            (table, setting, source, level)
        })
        .collect();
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
async fn writes_wait_for_a_standby_when_the_session_waits_for_this_disk_only(pool: PgPool) {
    settings(pool, "set synchronous_commit = local", "on").await;
}

#[sqlx::test(migrations = false)]
async fn writes_wait_for_a_flush_when_the_session_waits_for_a_standby_to_write(pool: PgPool) {
    settings(pool, "set synchronous_commit = remote_write", "on").await;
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
async fn a_migration_raises_a_setting_that_waits_for_less(pool: PgPool) {
    for setup in [
        "set synchronous_commit = local",
        "set synchronous_commit = remote_write",
    ] {
        run(
            &pool,
            "drop event trigger if exists note; drop function if exists public.note_ddl;
                    drop table if exists public.seen;
                    drop schema if exists geekofio, geekofio_migrations cascade",
        )
        .await;
        let seen = migration_settings(pool.clone(), setup).await;
        assert_eq!(seen, [("on".to_owned(), "session".to_owned())], "{setup}");
    }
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
