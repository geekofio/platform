//! The record that the pilot has ended, against a real database, as each role.

mod common;
#[path = "common/pilot.rs"]
mod record;

use std::time::SystemTime;

use common::{code, near, run, session};
use geekofio_store::pilot::{self, EndError, Pilot};
use geekofio_store::{StoreError, transaction};
use record::{ALL, BY_HAND, PERMISSION_DENIED, broken_row, constraint, raw, roles};
use sqlx::PgPool;

const AS_AUDITOR: &str = "set role geekofio_auditor";

const INSERT: &str = "insert into geekofio.pilot_end
    (legal_entity_exists, insured, may_lawfully_employ, results_published)
    values (true, true, true, true)";

async fn rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.pilot_end")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn with_no_record_the_pilot_has_not_ended(pool: PgPool) {
    let roles = roles(pool).await;

    for session in [&roles.owner, &roles.gateway, &roles.steward] {
        assert_eq!(pilot::ended(session).await.unwrap(), Pilot::Running);
    }
}

#[sqlx::test(migrations = false)]
async fn the_record_says_when_and_who_and_every_role_that_reads_it_agrees(pool: PgPool) {
    let roles = roles(pool).await;

    pilot::end(&roles.steward, ALL).await.unwrap();

    let Pilot::Ended(ending) = pilot::ended(&roles.gateway).await.unwrap() else {
        panic!("not ended");
    };
    assert!(near(ending.at(), SystemTime::now()), "{ending:?}");
    let login: String = sqlx::query_scalar("select session_user::text")
        .fetch_one(&roles.steward)
        .await
        .unwrap();
    let stored: i64 = sqlx::query_scalar(
        "select (extract(epoch from ended_at) * 1000000)::int8 from geekofio.pilot_end",
    )
    .fetch_one(&roles.owner)
    .await
    .unwrap();
    let since = ending.at().duration_since(SystemTime::UNIX_EPOCH).unwrap();
    assert_eq!(u128::try_from(stored).unwrap(), since.as_micros());
    let auditor = session(&roles.owner, AS_AUDITOR).await;
    for session in [&roles.steward, &auditor] {
        assert_eq!(
            pilot::ended(session).await.unwrap(),
            Pilot::Ended(ending.clone())
        );
        assert_eq!(pilot::recorded_by(session).await.unwrap(), login);
    }
}

#[sqlx::test(migrations = false)]
async fn the_gateway_reads_whether_the_pilot_ended_and_not_who_recorded_it(pool: PgPool) {
    let roles = roles(pool).await;
    pilot::end(&roles.steward, ALL).await.unwrap();

    let read = pilot::ended(&roles.gateway).await.unwrap();
    assert!(matches!(read, Pilot::Ended(_)), "{read:?}");

    let by = pilot::recorded_by(&roles.gateway).await;
    assert!(
        matches!(&by, Err(StoreError::Database(e))
            if code(e).as_deref() == Some(PERMISSION_DENIED)),
        "{by:?}"
    );
    for sql in [
        "select ended_by from geekofio.pilot_end",
        "select * from geekofio.pilot_end",
    ] {
        let error = raw(&roles.gateway, sql).await.unwrap_err();
        assert_eq!(code(&error).as_deref(), Some(PERMISSION_DENIED), "{sql}");
    }
}

#[sqlx::test(migrations = false)]
async fn with_no_record_nobody_recorded_it(pool: PgPool) {
    let roles = roles(pool).await;

    let by = pilot::recorded_by(&roles.steward).await;

    assert!(
        matches!(by, Err(StoreError::Database(sqlx::Error::RowNotFound))),
        "{by:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn the_function_and_triggers_are_fixed(pool: PgPool) {
    let roles = roles(pool).await;

    /// Name, definer, settings, owned by the migrator, grants to anyone else.
    type Function = (String, bool, Option<Vec<String>>, bool, i64);
    let functions: Vec<Function> = sqlx::query_as(
        "select proname::text, prosecdef, proconfig, proowner = current_user::regrole,
                (select count(*) from aclexplode(coalesce(proacl, acldefault('f', proowner)))
                  where grantee <> proowner)
           from pg_proc where pronamespace = 'geekofio'::regnamespace
            and starts_with(proname::text, 'pilot_') order by 1",
    )
    .fetch_all(&roles.owner)
    .await
    .unwrap();
    let path = vec!["search_path=pg_catalog, pg_temp".to_owned()];
    let expected = ["pilot_end_allowed", "pilot_end_not_on_a_test_instance"]
        .map(|name| (name.to_owned(), false, Some(path.clone()), true, 0));
    assert_eq!(functions, expected);

    let triggers: Vec<(String, String)> = sqlx::query_as(
        "select tgname::text, tgenabled::text from pg_trigger
          where starts_with(tgname::text, 'pilot_') order by 1",
    )
    .fetch_all(&roles.owner)
    .await
    .unwrap();
    assert_eq!(
        triggers,
        [
            "pilot_end_allowed",
            "pilot_end_is_final",
            "pilot_end_not_on_a_test_instance",
        ]
        .map(|name| (name.to_owned(), "A".to_owned()))
    );
}

#[sqlx::test(migrations = false)]
async fn a_record_with_any_gate_false_or_missing_is_refused(pool: PgPool) {
    let roles = roles(pool).await;
    let gates = [
        ("legal_entity_exists", "pilot_end_entity_exists"),
        ("insured", "pilot_end_insured"),
        ("may_lawfully_employ", "pilot_end_may_employ"),
        ("results_published", "pilot_end_results_published"),
    ];

    for (column, check) in gates {
        for value in ["false", "null", "default"] {
            let values: Vec<&str> = gates
                .iter()
                .map(|(other, _)| if *other == column { value } else { "true" })
                .collect();
            let sql = format!(
                "insert into geekofio.pilot_end
                    (legal_entity_exists, insured, may_lawfully_employ, results_published)
                 values ({})",
                values.join(", ")
            );
            let error = raw(&roles.steward, &sql).await.unwrap_err();
            if value == "false" {
                assert_eq!(constraint(&error), Some(check), "{error}");
            } else {
                assert_eq!(code(&error).as_deref(), Some("23502"), "{error}");
            }
        }
    }
    for gate in 0..4 {
        let mut some = ALL;
        match gate {
            0 => some.legal_entity_exists = false,
            1 => some.insured = false,
            2 => some.may_lawfully_employ = false,
            _ => some.results_published = false,
        }
        let refused = pilot::end(&roles.steward, some).await;
        assert!(
            matches!(refused, Err(EndError::Unconfirmed)),
            "{gate}: {refused:?}"
        );
    }
    assert_eq!(rows(&roles.owner).await, 0);
    pilot::end(&roles.steward, ALL).await.unwrap();
    assert_eq!(rows(&roles.owner).await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_second_record_is_refused(pool: PgPool) {
    let roles = roles(pool).await;
    pilot::end(&roles.steward, ALL).await.unwrap();
    let first = pilot::ended(&roles.gateway).await.unwrap();

    let again = pilot::end(&roles.steward, ALL).await;

    assert!(matches!(again, Err(EndError::AlreadyEnded)), "{again:?}");
    assert_eq!(rows(&roles.owner).await, 1);
    assert_eq!(pilot::ended(&roles.gateway).await.unwrap(), first);
    // The key alone does not hold it to one row.
    let other = "insert into geekofio.pilot_end
        (singleton, ended_at, ended_by, legal_entity_exists, insured, may_lawfully_employ,
         results_published)
        values (false, now(), 'x', true, true, true, true)";
    run(&roles.owner, BY_HAND).await;
    let error = raw(&roles.owner, other).await.unwrap_err();
    assert_eq!(constraint(&error), Some("pilot_end_single"), "{error}");
}

#[sqlx::test(migrations = false)]
async fn the_record_is_never_changed_or_removed(pool: PgPool) {
    let roles = roles(pool).await;
    pilot::end(&roles.steward, ALL).await.unwrap();
    let auditor = session(&roles.owner, AS_AUDITOR).await;
    let replica = session(&roles.owner, "set session_replication_role = replica").await;

    for sql in [
        "update geekofio.pilot_end set ended_by = 'x'",
        "delete from geekofio.pilot_end",
        "truncate geekofio.pilot_end",
    ] {
        for session in [&roles.gateway, &roles.steward, &auditor] {
            let error = raw(session, sql).await.unwrap_err();
            assert_eq!(code(&error).as_deref(), Some(PERMISSION_DENIED), "{sql}");
        }
        for owner in [&roles.owner, &replica] {
            let error = raw(owner, sql).await.unwrap_err();
            assert_eq!(code(&error).as_deref(), Some("23001"), "{sql}: {error}");
        }
    }
    run(&roles.owner, BY_HAND).await;
    let upsert = "insert into geekofio.pilot_end
            (ended_at, ended_by, legal_entity_exists, insured, may_lawfully_employ,
             results_published)
         values (now(), 'x', true, true, true, true)
         on conflict (singleton) do update set ended_by = 'x'";
    let error = raw(&roles.owner, upsert).await.unwrap_err();
    assert_eq!(code(&error).as_deref(), Some("23001"), "{error}");
    assert_eq!(rows(&roles.owner).await, 1);
}

#[sqlx::test(migrations = false)]
async fn the_gateway_cannot_end_the_pilot(pool: PgPool) {
    let roles = roles(pool).await;
    let auditor = session(&roles.owner, AS_AUDITOR).await;

    for session in [&roles.gateway, &auditor] {
        let error = raw(session, INSERT).await.unwrap_err();
        assert_eq!(code(&error).as_deref(), Some(PERMISSION_DENIED), "{error}");
        let refused = pilot::end(session, ALL).await;
        assert!(
            matches!(&refused, Err(EndError::Database(e))
                if code(e).as_deref() == Some(PERMISSION_DENIED)),
            "{refused:?}"
        );
    }
    assert_eq!(pilot::ended(&roles.gateway).await.unwrap(), Pilot::Running);
    pilot::end(&roles.steward, ALL).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_mistaken_table_grant_or_the_owner_still_cannot_end_the_pilot(pool: PgPool) {
    let roles = roles(pool).await;
    run(
        &roles.owner,
        "grant insert on geekofio.pilot_end to geekofio_gateway",
    )
    .await;

    // A replica session skips triggers that are not `always`.
    let replica = session(&roles.owner, "set session_replication_role = replica").await;
    for session in [&roles.owner, &roles.gateway, &replica] {
        let refused = pilot::end(session, ALL).await;
        assert!(matches!(refused, Err(EndError::NotSteward)), "{refused:?}");
    }
    assert_eq!(rows(&roles.owner).await, 0);
    pilot::end(&roles.steward, ALL).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn the_database_stamps_the_record_whatever_is_sent(pool: PgPool) {
    let roles = roles(pool).await;
    let sql = "insert into geekofio.pilot_end
        (ended_at, ended_by, legal_entity_exists, insured, may_lawfully_employ,
         results_published)
        values ('2001-01-01', 'someone else', true, true, true, true)";
    let refused = raw(&roles.steward, sql).await.unwrap_err();
    assert_eq!(code(&refused).as_deref(), Some(PERMISSION_DENIED));

    run(
        &roles.owner,
        "grant insert on geekofio.pilot_end to geekofio_steward",
    )
    .await;
    raw(&roles.steward, sql).await.unwrap();

    let Pilot::Ended(ending) = pilot::ended(&roles.gateway).await.unwrap() else {
        panic!("not ended");
    };
    assert!(near(ending.at(), SystemTime::now()), "{ending:?}");
    let by = pilot::recorded_by(&roles.steward).await.unwrap();
    assert_ne!(by, "someone else");
}

#[sqlx::test(migrations = false)]
async fn a_record_that_cannot_be_read_is_an_error_and_never_an_end(pool: PgPool) {
    let roles = roles(pool).await;
    pilot::end(&roles.steward, ALL).await.unwrap();
    run(
        &roles.owner,
        "revoke select on geekofio.pilot_end from geekofio_gateway",
    )
    .await;

    let read = pilot::ended(&roles.gateway).await;

    assert!(
        matches!(&read, Err(StoreError::Database(e))
            if code(e).as_deref() == Some(PERMISSION_DENIED)),
        "{read:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_look_alike_table_on_the_search_path_ends_nothing(pool: PgPool) {
    let roles = roles(pool).await;
    run(
        &roles.owner,
        "create table public.pilot_end as
             select now() as ended_at, 'x'::text as ended_by, true as legal_entity_exists,
                    true as insured, true as may_lawfully_employ, true as results_published;
         grant select on public.pilot_end to public",
    )
    .await;
    let shadowed = session(&roles.owner, "set search_path = public, pg_catalog").await;
    run(
        &shadowed,
        "create temp table pilot_end as select * from public.pilot_end;
         grant select on pilot_end to public;
         set role geekofio_gateway",
    )
    .await;

    assert_eq!(pilot::ended(&shadowed).await.unwrap(), Pilot::Running);
}

#[sqlx::test(migrations = false)]
async fn a_row_with_a_false_gate_is_not_an_end(pool: PgPool) {
    let breaking = "alter table geekofio.pilot_end drop constraint pilot_end_entity_exists";
    broken_row(&pool, breaking, "now()", "false").await;

    let read = pilot::ended(&pool).await;

    assert!(matches!(read, Err(StoreError::PilotRecord)), "{read:?}");
}

#[sqlx::test(migrations = false)]
async fn a_row_with_a_null_gate_is_not_an_end(pool: PgPool) {
    let breaking = "alter table geekofio.pilot_end alter column legal_entity_exists drop not null";
    broken_row(&pool, breaking, "now()", "null").await;

    let read = pilot::ended(&pool).await;

    assert!(matches!(read, Err(StoreError::PilotRecord)), "{read:?}");
}

#[sqlx::test(migrations = false)]
async fn two_rows_are_not_an_end_and_spoil_a_transaction(pool: PgPool) {
    let breaking = "alter table geekofio.pilot_end drop constraint pilot_end_once";
    broken_row(&pool, breaking, "now()", "true").await;
    run(
        &pool,
        "insert into geekofio.pilot_end select * from geekofio.pilot_end",
    )
    .await;

    let read = pilot::ended(&pool).await;
    assert!(matches!(read, Err(StoreError::PilotRecord)), "{read:?}");

    let mut open = transaction(&pool).await.unwrap();
    let read = pilot::ended_in(&mut open).await;
    assert!(matches!(read, Err(StoreError::PilotRecord)), "{read:?}");
    let committed = open.commit().await;
    assert!(
        matches!(committed, Err(StoreError::Spoiled)),
        "{committed:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_time_that_cannot_be_held_is_not_an_end(pool: PgPool) {
    broken_row(&pool, "select 1", "'1960-01-01'", "true").await;

    let read = pilot::ended(&pool).await;

    assert!(matches!(read, Err(StoreError::Time)), "{read:?}");
}

#[sqlx::test(migrations = false)]
async fn a_transaction_reads_the_record_and_still_commits(pool: PgPool) {
    let roles = roles(pool).await;

    let mut open = transaction(&roles.gateway).await.unwrap();
    assert_eq!(pilot::ended_in(&mut open).await.unwrap(), Pilot::Running);
    pilot::end(&roles.steward, ALL).await.unwrap();
    let read = pilot::ended_in(&mut open).await.unwrap();
    assert!(matches!(read, Pilot::Ended(_)), "{read:?}");
    open.commit().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_write_gives_up_on_a_lock_held_too_long(pool: PgPool) {
    let roles = roles(pool).await;
    let mut held = roles.owner.begin().await.unwrap();
    sqlx::query("lock table geekofio.pilot_end in exclusive mode")
        .execute(&mut *held)
        .await
        .unwrap();

    let refused = pilot::end(&roles.steward, ALL).await;

    assert!(matches!(refused, Err(EndError::Busy)), "{refused:?}");
    held.rollback().await.unwrap();
}
