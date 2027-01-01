//! Whoever holds a role stops the system, charter 3.6, and does nothing else.

#[path = "common/ledger.rs"]
mod books;
mod common;

use books::{CHECK_VIOLATION, denied, execute, ok, refused};
use common::approval::{claim, claim_code, digest_of, file, intact, publish, roles};
use common::audit::{append, assert_sound, database_code};
use common::planted::PLANTED;
use common::{DAY, LAPSED, check_in, code, decide, migrate, run, session};
use geekofio_store::approval::{self, Claim};
use geekofio_store::lease::{self, LeaseState};
use geekofio_store::stop::{self, NoteError, StopError};
use geekofio_store::{StoreError, pilot, text};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

const AS_HOLDER: &str = "set role geekofio_role_holder";
const PERMISSION_DENIED: &str = "42501";
const RESTRICT_VIOLATION: &str = "23001";
const STOP: &str = "insert into geekofio.steward_stop default values";
const MIGRATION: &str = include_str!("../migrations/0031_stop_roles.sql");
const NOTE: &str = "zyzzyva jukebox vexed";

/// The gateway's, the steward's and a role holder's sessions.
async fn all(pool: &PgPool) -> (PgPool, PgPool, PgPool) {
    migrate(pool).await;
    let (gateway, steward) = roles(pool).await;
    (gateway, steward, session(pool, AS_HOLDER).await)
}

async fn assert_stopped(pool: &PgPool) {
    let reading = lease::read(pool).await;
    assert!(
        matches!(reading.state(), LeaseState::Stopped),
        "{reading:?}"
    );
    assert_eq!(decide(&reading), LAPSED);
}

/// The roles of the stops, oldest first.
async fn by_role(pool: &PgPool) -> Vec<Option<String>> {
    sqlx::query_scalar("select by_role from geekofio.steward_stop order by id")
        .fetch_all(pool)
        .await
        .unwrap()
}

fn said(role: &str) -> Option<String> {
    Some(role.to_owned())
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn texts(pool: &PgPool) -> i64 {
    count(pool, "select count(*) from geekofio.kept_text").await
}

#[sqlx::test(migrations = false)]
async fn a_role_holders_stop_ends_what_a_stewards_would(pool: PgPool) {
    let (gateway, steward, holder) = all(&pool).await;
    check_in(&steward, DAY).await;
    let approved = file(&gateway, &publish()).await;
    let digest = digest_of(&steward, approved).await;
    approval::decide(&steward, approved, true, &digest)
        .await
        .unwrap();
    let waiting = file(&gateway, &publish()).await;
    let waiting_digest = digest_of(&steward, waiting).await;

    let made = stop::stop(&holder, Some(NOTE)).await.unwrap();

    assert!(made.note_lost.is_none(), "{:?}", made.note_lost);
    assert_stopped(&gateway).await;
    let outcome = claim(&gateway, approved, &publish()).await;
    assert!(matches!(outcome, Claim::Ended), "{outcome:?}");
    assert!(intact(&steward).await.is_empty());
    let ended = approval::decide(&steward, waiting, true, &waiting_digest).await;
    assert!(matches!(ended, Err(StoreError::ApprovalEnded)), "{ended:?}");
    let filed = approval::request(&gateway, &publish().proposal(), DAY).await;
    assert!(matches!(filed, Err(StoreError::Stopped)), "{filed:?}");

    let note = stop::latest(&steward).await.unwrap().unwrap().note.unwrap();
    let kept = text::read(&steward, note.text).await.unwrap();
    assert_eq!(kept.as_deref(), Some(NOTE));
    assert_eq!(text::read(&gateway, note.text).await.unwrap(), None);

    stop::resume(&steward, made.id, "reviewed").await.unwrap();
    check_in(&steward, DAY).await;
    let outcome = claim(&gateway, approved, &publish()).await;
    assert!(matches!(outcome, Claim::Ended), "{outcome:?}");
}

#[sqlx::test(migrations = false)]
async fn a_role_holders_note_is_held_to_the_stewards_rules(pool: PgPool) {
    let (gateway, _, holder) = all(&pool).await;
    for (note, expected) in [
        (" ", "Blank"),
        (&*"x".repeat(501), "TooLong"),
        ("two\nlines", "Unprintable"),
    ] {
        let made = stop::stop(&holder, Some(note)).await.unwrap();
        let lost = made.note_lost.map(|lost| format!("{lost:?}"));
        assert_eq!(lost.as_deref(), Some(expected));
    }
    assert_stopped(&gateway).await;
    assert_eq!(texts(&pool).await, 0);
}

#[sqlx::test(migrations = false)]
async fn the_log_says_which_role_stopped_once_for_each_stop(pool: PgPool) {
    let (gateway, steward, holder) = all(&pool).await;
    stop::stop(&holder, Some(NOTE)).await.unwrap();
    let id = stop::stop(&steward, None).await.unwrap().id;
    stop::resume(&steward, id, "reviewed").await.unwrap();
    append(&gateway).await;
    append(&gateway).await;

    let logged: Vec<(String, String)> = sqlx::query_as(
        "select resource, context::text from geekofio.audit_entry
          where resource like 'Geekofio::Stop::%' order by sequence",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let of = |stop: i64| format!(r#"Geekofio::Stop::"{stop}""#);
    let resources: Vec<&String> = logged.iter().map(|entry| &entry.0).collect();
    assert_eq!(resources, [&of(id.0 - 1), &of(id.0), &of(id.0)]);
    let role = |context: &str| {
        let nodes: Vec<(Option<String>, String, serde_json::Value)> =
            serde_json::from_str(context).unwrap();
        nodes
            .into_iter()
            .find(|node| node.0.as_deref() == Some("byRole"))
            .map(|node| node.2.as_str().unwrap().to_owned())
    };
    let roles: Vec<_> = logged.iter().map(|entry| role(&entry.1)).collect();
    assert_eq!(
        roles,
        [said("geekofio_role_holder"), said("geekofio_steward"), None]
    );
    assert_sound(&gateway).await;
}

#[sqlx::test(migrations = false)]
async fn no_writer_says_which_role_stopped(pool: PgPool) {
    let (gateway, steward, holder) = all(&pool).await;
    let forged = "insert into geekofio.steward_stop (by_role) values ('geekofio_steward')";
    for role in [&gateway, &steward, &holder] {
        denied(role, forged).await;
    }
    ok(&holder, STOP).await;
    ok(&steward, STOP).await;
    // The tables' owner, a superuser here, may name the column and is overruled.
    let replica = session(&pool, "set session_replication_role = replica").await;
    for owner in [&pool, &replica] {
        ok(
            owner,
            "insert into geekofio.steward_stop (by_role) values ('geekofio_role_holder')",
        )
        .await;
    }
    ok(
        &replica,
        "set role geekofio_role_holder;
         insert into geekofio.steward_stop default values;
         reset role",
    )
    .await;
    assert_eq!(
        by_role(&pool).await,
        [
            said("geekofio_role_holder"),
            said("geekofio_steward"),
            said("other"),
            said("other"),
            said("geekofio_role_holder")
        ]
    );

    let change = "update geekofio.steward_stop set by_role = null";
    for role in [&gateway, &steward, &holder] {
        denied(role, change).await;
    }
    for owner in [&pool, &replica] {
        refused(owner, change, RESTRICT_VIOLATION, None).await;
    }
}

/// The role a stop is recorded under when `login` makes it, in a transaction that is rolled
/// back, so that no role outlives the test.
async fn recorded_for(pool: &PgPool, make: &str) -> String {
    let mut transaction = pool.begin().await.unwrap();
    let sql = format!(
        "create role stop_member nologin;
         {make};
         set local role stop_member;
         {STOP}"
    );
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(&mut *transaction)
        .await
        .unwrap();
    let role = sqlx::query_scalar("select by_role from geekofio.steward_stop")
        .fetch_one(&mut *transaction)
        .await
        .unwrap();
    transaction.rollback().await.unwrap();
    role
}

// One test makes the role, so that no two transactions make it at once.
#[sqlx::test(migrations = false)]
async fn a_member_is_recorded_by_the_role_it_holds_and_never_by_its_name(pool: PgPool) {
    migrate(&pool).await;
    for (make, role) in [
        (
            "grant geekofio_role_holder to stop_member",
            "geekofio_role_holder",
        ),
        ("grant geekofio_steward to stop_member", "geekofio_steward"),
        (
            "grant geekofio_steward, geekofio_role_holder to stop_member",
            "geekofio_steward",
        ),
        // Neither role: a grant of the deployment's own.
        (
            "grant usage on schema geekofio to stop_member;
             grant select, insert on geekofio.steward_stop to stop_member",
            "other",
        ),
    ] {
        assert_eq!(recorded_for(&pool, make).await, role, "{make}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_role_holder_does_nothing_but_stop(pool: PgPool) {
    let (gateway, steward, holder) = all(&pool).await;
    check_in(&steward, DAY).await;
    let waiting = file(&gateway, &publish()).await;
    let digest = digest_of(&steward, waiting).await;
    ok(&holder, STOP).await;

    for sql in [
        // Resume, check in, decide or file a request, use an approval.
        "insert into geekofio.steward_resume (stop_id, text_id, fingerprint)
         values (1, 1, decode(repeat('00', 32), 'hex'))",
        "insert into geekofio.steward_check_in (expires_at) values (now() + interval '1 day')",
        "insert into geekofio.approval_decision (request_id, approved, digest)
         values (1, true, decode(repeat('00', 32), 'hex'))",
        "insert into geekofio.approval_request (chain, action) values ('{a}', 'a')",
        "insert into geekofio.approval_use (request_id) values (1)",
        // Fund, set the cap, retire, and the pilot's and the charter's records.
        "insert into geekofio.ledger_transaction (kind, amount_micros) values ('fund', 1)",
        "insert into geekofio.spending_cap (micros) values (1)",
        "insert into geekofio.agent_retirement (agent_id) values (1)",
        "insert into geekofio.agent_kind_retirement (kind_id) values (1)",
        "insert into geekofio.pilot_end (results_published) values (true)",
        "insert into geekofio.charter_in_force (charter_version) values ('v1.0.0')",
        // Read requests, approvals, the ledger, the lease, the log and the registry.
        "select * from geekofio.approval_request",
        "select * from geekofio.approval_decision",
        "select * from geekofio.approval_use",
        "select * from geekofio.ledger_account",
        "select * from geekofio.ledger_transaction",
        "select * from geekofio.steward_check_in",
        "select * from geekofio.audit_entry",
        "select * from geekofio.agent",
        // Undo a stop, or delete a text.
        "delete from geekofio.steward_stop",
        "delete from geekofio.kept_text",
        "update geekofio.kept_text set body = 'x'",
        "truncate geekofio.kept_text",
        "select written_at from geekofio.kept_text",
    ] {
        denied(&holder, sql).await;
    }

    let decided = approval::decide(&holder, waiting, true, &digest).await;
    assert_eq!(database_code(&decided), PERMISSION_DENIED, "{decided:?}");
    let ended = pilot::ended(&holder).await;
    assert!(ended.is_err(), "{ended:?}");
    assert!(
        stop::resume(&holder, stop_id(&pool).await, "x")
            .await
            .is_err()
    );
    assert!(lease::check_in(&holder, DAY).await.is_err());

    // Every other table, view and sequence, whichever part made it.
    let others: Vec<(String, bool)> = sqlx::query_as(
        "select oid::regclass::text, relkind = 'S' from pg_class
          where relnamespace = 'geekofio'::regnamespace
            and relkind in ('r', 'p', 'v', 'm', 'f', 'S')
            and relname not in ('kept_text', 'steward_stop', 'steward_resume')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(others.len() > 20, "{others:?}");
    for (name, sequence) in others {
        let statements = if sequence {
            vec![
                format!("select * from {name}"),
                format!("select pg_catalog.nextval('{name}')"),
            ]
        } else {
            vec![
                format!("select * from {name}"),
                format!("delete from {name}"),
                format!("truncate {name}"),
                format!("insert into {name} default values"),
            ]
        };
        for sql in statements {
            denied(&holder, sql).await;
        }
    }
    let callable = count(
        &pool,
        "select count(*) from pg_proc
          where pronamespace = 'geekofio'::regnamespace
            and has_function_privilege('geekofio_role_holder', oid, 'execute')",
    )
    .await;
    assert_eq!(callable, 0);
}

async fn stop_id(pool: &PgPool) -> stop::StopId {
    stop::latest(pool).await.unwrap().unwrap().id
}

async fn visible(connection: &mut PgConnection) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.kept_text")
        .fetch_one(connection)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_role_holder_reads_no_text_but_the_one_it_is_writing(pool: PgPool) {
    let (gateway, steward, holder) = all(&pool).await;
    text::keep(&gateway, "the gateway's").await.unwrap();
    let id = stop::stop(&steward, Some(NOTE)).await.unwrap().id;
    stop::resume(&steward, id, "reviewed").await.unwrap();
    stop::stop(&holder, Some("its own")).await.unwrap();
    assert_eq!(texts(&pool).await, 4);

    assert_eq!(texts(&holder).await, 0);
    let note = stop::latest(&holder).await.unwrap().unwrap().note.unwrap();
    assert_eq!(text::read(&holder, note.text).await.unwrap(), None);

    let mut writing = holder.begin().await.unwrap();
    sqlx::query("insert into geekofio.kept_text (body) values ('mine')")
        .execute(&mut *writing)
        .await
        .unwrap();
    assert_eq!(visible(&mut writing).await, 1);
    // One written and committed by another since this transaction began.
    text::keep(&steward, "another's").await.unwrap();
    assert_eq!(visible(&mut writing).await, 1);
    writing.rollback().await.unwrap();

    // One from before a dump and restore, under the id this transaction has.
    let mut restored = holder.begin().await.unwrap();
    let xid: String = sqlx::query_scalar("select pg_catalog.pg_current_xact_id()::text")
        .fetch_one(&mut *restored)
        .await
        .unwrap();
    let old = format!(
        "insert into geekofio.kept_text (body, by_steward, written_at, written_in)
         values ('old', true, '2000-01-01', '{xid}')"
    );
    execute(&pool, old).await.unwrap();
    assert_eq!(visible(&mut restored).await, 0);
    restored.rollback().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_role_holder_names_no_text_but_its_own(pool: PgPool) {
    let (_, steward, holder) = all(&pool).await;
    let (theirs, print) = text::keep(&steward, "the steward's").await.unwrap();
    let sql = format!(
        "insert into geekofio.steward_stop (text_id, fingerprint) values ({}, '\\x{print}')",
        theirs.0
    );
    let by = Some("steward_stop_note_kept");
    refused(&holder, sql, CHECK_VIOLATION, by).await;
}

#[sqlx::test(migrations = false)]
async fn the_gateway_still_cannot_stop(pool: PgPool) {
    let (gateway, _, _) = all(&pool).await;
    for note in [None, Some(NOTE)] {
        let refused = stop::stop(&gateway, note).await;
        assert!(
            matches!(refused, Err(StopError::Database(_))),
            "{refused:?}"
        );
    }
    denied(&gateway, STOP).await;
    assert_eq!(by_role(&pool).await, Vec::<Option<String>>::new());
    let member: bool = sqlx::query_scalar(
        "select pg_catalog.pg_has_role('geekofio_gateway', 'geekofio_role_holder', 'member')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!member);
}

#[sqlx::test(migrations = false)]
async fn an_unreadable_stop_record_refuses_everything(pool: PgPool) {
    let (gateway, steward, holder) = all(&pool).await;
    check_in(&steward, DAY).await;
    let approved = file(&gateway, &publish()).await;
    let digest = digest_of(&steward, approved).await;
    approval::decide(&steward, approved, true, &digest)
        .await
        .unwrap();
    run(
        &pool,
        "revoke select on geekofio.steward_stop
           from geekofio_gateway, geekofio_steward, geekofio_role_holder",
    )
    .await;

    let reading = lease::read(&gateway).await;
    assert!(
        matches!(reading.state(), LeaseState::Unreadable(_)),
        "{reading:?}"
    );
    assert_eq!(decide(&reading), LAPSED);
    let outcome = claim(&gateway, approved, &publish()).await;
    assert_eq!(claim_code(&outcome).as_deref(), Some(PERMISSION_DENIED));
    let filed = approval::request(&gateway, &publish().proposal(), DAY).await;
    assert_eq!(database_code(&filed), PERMISSION_DENIED);
    // A role holder cannot read back the stop it would write, and writes none.
    let stopped = stop::stop(&holder, None).await;
    assert!(
        matches!(stopped, Err(StopError::Database(_))),
        "{stopped:?}"
    );
    assert_eq!(by_role(&pool).await, Vec::<Option<String>>::new());
}

#[sqlx::test(migrations = false)]
async fn an_unreadable_resume_record_loses_the_note_and_keeps_the_stop(pool: PgPool) {
    let (gateway, _, holder) = all(&pool).await;
    run(
        &pool,
        "revoke select on geekofio.steward_resume from geekofio_role_holder",
    )
    .await;
    let made = stop::stop(&holder, Some(NOTE)).await.unwrap();
    assert!(
        matches!(made.note_lost, Some(NoteError::Database(_))),
        "{:?}",
        made.note_lost
    );
    assert_stopped(&gateway).await;
}

/// Runs the role's part of the migration again over a role changed by `change`, and rolls it
/// back.
async fn add_role_over(pool: &PgPool, change: &str) -> Result<(), sqlx::Error> {
    let part = MIGRATION
        .split_once("-- Null only for a stop")
        .expect("the part that makes the role")
        .0;
    let mut transaction = pool.begin().await?;
    for sql in [change, part] {
        sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
            .execute(&mut *transaction)
            .await?;
    }
    transaction.rollback().await
}

// One test changes the role, inside transactions that never commit.
#[sqlx::test(migrations = false)]
async fn an_adopted_role_holder_that_can_do_more_stops_the_migration(pool: PgPool) {
    migrate(&pool).await;
    add_role_over(&pool, "select 1").await.unwrap();
    let absent = format!(
        "alter role geekofio_role_holder rename to set_aside_role_holder;
         {PLANTED};
         set local search_path = public, pg_catalog"
    );
    add_role_over(&pool, &absent).await.unwrap();

    let mut changes: Vec<(String, &str)> = [
        "superuser",
        "createrole",
        "createdb",
        "replication",
        "bypassrls",
        "login",
    ]
    .map(|attribute| {
        (
            format!("alter role geekofio_role_holder {attribute}"),
            "role geekofio_role_holder has attributes it must not have",
        )
    })
    .into();
    for change in [
        "grant pg_read_all_data to geekofio_role_holder",
        "grant geekofio_steward to geekofio_role_holder",
    ] {
        changes.push((
            change.to_owned(),
            "role geekofio_role_holder is a member of another role",
        ));
    }
    for (change, refusal) in changes {
        let error = add_role_over(&pool, &change).await.expect_err(&change);
        let message = error.as_database_error().map(|e| e.message());
        assert_eq!(message, Some(refusal), "{change}: {error}");
    }
}

const LOCK_NOT_AVAILABLE: &str = "55P03";

/// Pins what is still possible: a transaction left open on a stop, even one that writes no
/// row, holds up whatever waits for the gate.
#[sqlx::test(migrations = false)]
async fn an_open_transaction_on_a_stop_holds_up_all_that_waits_for_the_gate(pool: PgPool) {
    let (gateway, steward, holder) = all(&pool).await;
    check_in(&steward, DAY).await;
    let approved = file(&gateway, &publish()).await;
    let digest = digest_of(&steward, approved).await;
    approval::decide(&steward, approved, true, &digest)
        .await
        .unwrap();
    let waiting = file(&gateway, &publish()).await;
    let impatient_steward = session(
        &pool,
        "set role geekofio_steward; set lock_timeout = '200ms'",
    )
    .await;
    let impatient_gateway = session(
        &pool,
        "set role geekofio_gateway; set lock_timeout = '200ms'",
    )
    .await;

    let mut open = holder.begin().await.unwrap();
    sqlx::raw_sql(
        "insert into geekofio.steward_stop (text_id) select 1 where false;
         set local idle_in_transaction_session_timeout = 0",
    )
    .execute(&mut *open)
    .await
    .unwrap();

    let resume = "insert into geekofio.steward_resume (stop_id, text_id, fingerprint)
        values (1, 1, decode(repeat('00', 32), 'hex'))";
    let check = "insert into geekofio.steward_check_in (expires_at)
        values (now() + interval '1 day')";
    let decision = format!(
        "insert into geekofio.approval_decision (request_id, approved, digest)
         select id, true, digest from geekofio.approval_request where id = {}",
        waiting.0
    );
    let used = format!(
        "insert into geekofio.approval_use (request_id) values ({})",
        approved.0
    );
    for sql in [STOP, resume, check, &decision] {
        refused(&impatient_steward, sql, LOCK_NOT_AVAILABLE, None).await;
    }
    refused(&impatient_gateway, used.clone(), LOCK_NOT_AVAILABLE, None).await;
    // Not stopped, and the lease still runs.
    let reading = lease::read(&gateway).await;
    assert!(
        matches!(reading.state(), LeaseState::Current),
        "{reading:?}"
    );

    open.rollback().await.unwrap();
    ok(&impatient_gateway, used).await;
    ok(&impatient_steward, decision).await;
    ok(&impatient_steward, STOP).await;
}

#[sqlx::test(migrations = false)]
async fn a_transaction_that_writes_the_gate_cannot_be_prepared(pool: PgPool) {
    let (_, steward, holder) = all(&pool).await;
    let (setting, database): (String, String) = sqlx::query_as(
        "select pg_catalog.current_setting('max_prepared_transactions'),
                pg_catalog.current_database()::text",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // CI turns prepared transactions on. With them off, nothing can be prepared at all.
    let enabled = setting != "0";
    if std::env::var_os("REQUIRE_PREPARED_TRANSACTIONS").is_some() {
        assert!(enabled, "max_prepared_transactions is 0");
    }
    // feature_not_supported, object_not_in_prerequisite_state
    let refusal = if enabled { "0A000" } else { "55000" };
    for (role, sql) in [
        (&holder, STOP),
        (
            &holder,
            "insert into geekofio.steward_stop (text_id) select 1 where false",
        ),
        (
            &holder,
            "savepoint one; insert into geekofio.steward_stop default values;
             release savepoint one",
        ),
        (&steward, STOP),
        (
            &steward,
            "insert into geekofio.steward_check_in (expires_at)
             select now() + interval '1 day' where false",
        ),
    ] {
        let mut open = role.begin().await.unwrap();
        sqlx::raw_sql(sql).execute(&mut *open).await.unwrap();
        // Names are the cluster's, so each database takes its own.
        let prepare = format!("prepare transaction '{database}'");
        let prepared = sqlx::raw_sql(AssertSqlSafe(prepare))
            .execute(&mut *open)
            .await;
        if prepared.is_ok() {
            // Left behind, it would hold this database open.
            run_as(&pool, format!("rollback prepared '{database}'")).await;
        }
        let error = prepared.expect_err(sql);
        assert_eq!(code(&error).as_deref(), Some(refusal), "{sql}: {error}");
    }
}

async fn run_as(pool: &PgPool, sql: String) {
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn one_statement_makes_at_most_one_stop(pool: PgPool) {
    let (_, steward, holder) = all(&pool).await;
    let of = |rows: u32| {
        format!(
            "insert into geekofio.steward_stop (text_id)
             select null::bigint from pg_catalog.generate_series(1, {rows})"
        )
    };
    let replica = session(&pool, "set session_replication_role = replica").await;
    let by = Some("steward_stop_one_a_statement");
    for role in [&holder, &steward, &pool, &replica] {
        refused(role, of(2), CHECK_VIOLATION, by).await;
    }
    assert_eq!(by_role(&pool).await, Vec::<Option<String>>::new());
    ok(&holder, of(1)).await;
    ok(&holder, of(0)).await;
    assert_eq!(by_role(&pool).await.len(), 1);
}

#[sqlx::test(migrations = false)]
async fn a_role_holder_keeps_a_text_only_with_the_stop_that_names_it(pool: PgPool) {
    let (gateway, steward, holder) = all(&pool).await;
    let alone = "insert into geekofio.kept_text (body) values ('x')";
    let by = Some("kept_text_named_by_stop");
    refused(&holder, alone, CHECK_VIOLATION, by).await;
    let replica = session(
        &pool,
        "set session_replication_role = replica; set role geekofio_role_holder",
    )
    .await;
    refused(&replica, alone, CHECK_VIOLATION, by).await;
    let kept = text::keep(&holder, "x").await;
    assert!(
        matches!(kept, Err(text::TextError::Database(_))),
        "{kept:?}"
    );

    // A stop that was checked and then rolled back names nothing.
    let mut open = holder.begin().await.unwrap();
    let id: i64 =
        sqlx::query_scalar("insert into geekofio.kept_text (body) values ('x') returning id")
            .fetch_one(&mut *open)
            .await
            .unwrap();
    let named = format!(
        "savepoint stop;
         insert into geekofio.steward_stop (text_id, fingerprint)
             values ({id}, decode(repeat('00', 32), 'hex'));
         set constraints all immediate;
         rollback to savepoint stop"
    );
    sqlx::raw_sql(AssertSqlSafe(named))
        .execute(&mut *open)
        .await
        .unwrap();
    let error = open.commit().await.unwrap_err();
    assert_eq!(code(&error).as_deref(), Some(CHECK_VIOLATION), "{error}");
    assert_eq!(texts(&pool).await, 0);

    let made = stop::stop(&holder, Some(NOTE)).await.unwrap();
    assert!(made.note_lost.is_none(), "{:?}", made.note_lost);
    text::keep(&steward, "the steward's").await.unwrap();
    text::keep(&gateway, "the gateway's").await.unwrap();
    assert_eq!(texts(&pool).await, 3);
}

#[sqlx::test(migrations = false)]
async fn a_stop_with_no_role_recorded_is_logged_without_one(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "alter table geekofio.steward_stop disable trigger steward_stop_by_role;
         insert into geekofio.steward_stop default values;
         alter table geekofio.steward_stop enable always trigger steward_stop_by_role",
    )
    .await;
    append(&pool).await;
    let context: String = sqlx::query_scalar(
        "select context::text from geekofio.audit_entry where resource like 'Geekofio::Stop::%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(context.contains("atMicros"), "{context}");
    assert!(!context.contains("byRole"), "{context}");
    assert_sound(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_role_made_before_the_migration_keeps_nothing_it_was_given(pool: PgPool) {
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
    let mut files: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    let (before, after): (Vec<_>, Vec<_>) = files.into_iter().partition(|path| {
        let name = path.file_name().unwrap().to_str().unwrap();
        name < "0031"
    });
    assert!(!after.is_empty());
    for path in before {
        run_as(&pool, std::fs::read_to_string(path).unwrap()).await;
    }
    run(
        &pool,
        "do $$ begin create role geekofio_role_holder nologin;
         exception when duplicate_object or unique_violation then null; end $$;
         grant create on schema geekofio to geekofio_role_holder;
         grant select on geekofio.ledger_account to geekofio_role_holder;
         grant usage on sequence geekofio.steward_stop_id_seq to geekofio_role_holder;
         grant execute on function geekofio.agent_retire_expired() to geekofio_role_holder",
    )
    .await;
    for path in after {
        run_as(&pool, std::fs::read_to_string(path).unwrap()).await;
    }

    let grants: Vec<(String, String)> = sqlx::query_as(
        "with acls as (
            select 'schema ' || nspname as target, (aclexplode(nspacl)).*
              from pg_namespace where nspname = 'geekofio'
            union all
            select relname || '.*', (aclexplode(relacl)).*
              from pg_class where relnamespace = 'geekofio'::regnamespace
            union all
            select relname || '.' || attname, (aclexplode(attacl)).*
              from pg_attribute join pg_class on pg_class.oid = attrelid
             where relnamespace = 'geekofio'::regnamespace
            union all
            select proname || '()', (aclexplode(proacl)).*
              from pg_proc where pronamespace = 'geekofio'::regnamespace
         )
         select privilege_type::text, target::text from acls
          where grantee = 'geekofio_role_holder'::regrole
          order by 1, 2",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let expected = [
        ("INSERT", "kept_text.body"),
        ("INSERT", "steward_stop.fingerprint"),
        ("INSERT", "steward_stop.text_id"),
        ("SELECT", "kept_text.body"),
        ("SELECT", "kept_text.by_steward"),
        ("SELECT", "kept_text.id"),
        ("SELECT", "kept_text.key"),
        ("SELECT", "steward_resume.*"),
        ("SELECT", "steward_stop.*"),
        ("USAGE", "schema geekofio"),
    ]
    .map(|(privilege, target)| (privilege.to_owned(), target.to_owned()));
    assert_eq!(grants, expected);
}
