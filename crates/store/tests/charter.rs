//! The record of the charter in force, against a real database, as each role.

#[path = "common/adoption.rs"]
mod adoption;
mod common;
#[path = "common/pilot.rs"]
mod record;

use std::time::Duration;

use adoption::{BROKEN, BY_HAND, COMMIT, POLICIES, broken_row, by_hand, release};
use common::{code, run, session};
use geekofio_store::StoreError;
use geekofio_store::charter::{self, AdoptError, InForce, Record};
use record::{PERMISSION_DENIED, constraint, raw, roles};
use sqlx::PgPool;

const AS_AUDITOR: &str = "set role geekofio_auditor";
const FINAL: &str = "23001";

fn insert() -> String {
    format!(
        "insert into geekofio.charter_in_force
            (charter_version, charter_commit, policies_sha256)
         values ('v1.2.3', {COMMIT}, {POLICIES})"
    )
}

fn recorded(version: &str) -> InForce {
    InForce::Recorded {
        version: version.to_owned(),
        commit: [0xab; 20],
        policies: [0xcd; 32],
    }
}

async fn rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.charter_in_force")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn with_no_record_none_is_in_force(pool: PgPool) {
    let roles = roles(pool).await;
    let auditor = session(&roles.owner, AS_AUDITOR).await;

    for session in [&roles.owner, &roles.gateway, &roles.steward, &auditor] {
        assert_eq!(charter::in_force(session).await.unwrap(), InForce::None);
    }
    for session in [&roles.steward, &auditor] {
        assert_eq!(charter::record(session).await.unwrap(), None);
    }
}

async fn recorder(pool: &PgPool) -> String {
    charter::record(pool).await.unwrap().unwrap().by
}

#[sqlx::test(migrations = false)]
async fn the_record_reads_back_and_says_who_made_it(pool: PgPool) {
    let roles = roles(pool).await;
    let auditor = session(&roles.owner, AS_AUDITOR).await;
    let mut given = release("v1.2.3");
    // Told apart byte by byte.
    given.commit = std::array::from_fn(|at| u8::try_from(at).unwrap());
    given.policies = std::array::from_fn(|at| u8::try_from(100 + at).unwrap());

    charter::adopt(&roles.steward, &given).await.unwrap();

    let login: String = sqlx::query_scalar("select session_user::text")
        .fetch_one(&roles.steward)
        .await
        .unwrap();
    let expected = InForce::Recorded {
        version: given.version.clone(),
        commit: given.commit,
        policies: given.policies,
    };
    for session in [&roles.gateway, &roles.steward, &auditor] {
        assert_eq!(charter::in_force(session).await.unwrap(), expected);
    }
    let expected = Record {
        release: given,
        by: login,
    };
    for session in [&roles.steward, &auditor] {
        let read = charter::record(session).await.unwrap();
        assert_eq!(read.as_ref(), Some(&expected));
    }
}

#[sqlx::test(migrations = false)]
async fn a_second_adoption_is_added_and_is_the_one_in_force(pool: PgPool) {
    let roles = roles(pool).await;
    run(&roles.owner, BY_HAND).await;
    by_hand(&roles.owner, "'v2.0.0'", COMMIT, POLICIES).await;
    run(
        &roles.owner,
        "alter table geekofio.charter_in_force
             enable always trigger charter_in_force_allowed",
    )
    .await;
    assert_eq!(recorder(&roles.steward).await, "x");

    // An older release is in force once it is the latest recorded.
    charter::adopt(&roles.steward, &release("v1.0.0"))
        .await
        .unwrap();

    assert_eq!(
        charter::in_force(&roles.gateway).await.unwrap(),
        recorded("v1.0.0")
    );
    let latest = charter::record(&roles.steward).await.unwrap().unwrap();
    assert_eq!(latest.release, release("v1.0.0"));
    assert_ne!(latest.by, "x");
    assert_eq!(rows(&roles.owner).await, 2);
}

#[sqlx::test(migrations = false)]
async fn the_gateway_reads_what_is_in_force_and_not_who_recorded_it(pool: PgPool) {
    let roles = roles(pool).await;
    charter::adopt(&roles.steward, &release("v1.2.3"))
        .await
        .unwrap();

    raw(
        &roles.gateway,
        "select id, recorded_at, charter_version, charter_commit, policies_sha256
           from geekofio.charter_in_force",
    )
    .await
    .unwrap();
    let read = charter::record(&roles.gateway).await;
    assert!(
        matches!(&read, Err(StoreError::Database(e))
            if code(e).as_deref() == Some(PERMISSION_DENIED)),
        "{read:?}"
    );
    for column in ["recorded_by", "*"] {
        let sql = format!("select {column} from geekofio.charter_in_force");
        let error = raw(&roles.gateway, &sql).await.unwrap_err();
        assert_eq!(code(&error).as_deref(), Some(PERMISSION_DENIED), "{sql}");
    }
}

#[sqlx::test(migrations = false)]
async fn only_the_steward_can_record(pool: PgPool) {
    let roles = roles(pool).await;
    let auditor = session(&roles.owner, AS_AUDITOR).await;
    let stranger = session(&roles.owner, "set role pg_monitor").await;

    for session in [&roles.gateway, &auditor, &stranger] {
        let error = raw(session, &insert()).await.unwrap_err();
        assert_eq!(code(&error).as_deref(), Some(PERMISSION_DENIED), "{error}");
        let refused = charter::adopt(session, &release("v1.2.3")).await;
        assert!(
            matches!(&refused, Err(AdoptError::Database(e))
                if code(e).as_deref() == Some(PERMISSION_DENIED)),
            "{refused:?}"
        );
    }
    assert_eq!(rows(&roles.owner).await, 0);
    raw(&roles.steward, &insert()).await.unwrap();
    assert_eq!(rows(&roles.owner).await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_mistaken_table_grant_or_the_owner_still_cannot_record(pool: PgPool) {
    let roles = roles(pool).await;
    run(
        &roles.owner,
        "grant insert on geekofio.charter_in_force to geekofio_gateway",
    )
    .await;

    // A replica session skips triggers that are not `always`.
    let replica = session(&roles.owner, "set session_replication_role = replica").await;
    for session in [&roles.owner, &roles.gateway, &replica] {
        let refused = charter::adopt(session, &release("v1.2.3")).await;
        assert!(
            matches!(refused, Err(AdoptError::NotSteward)),
            "{refused:?}"
        );
    }
    assert_eq!(rows(&roles.owner).await, 0);
    charter::adopt(&roles.steward, &release("v1.2.3"))
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn the_database_stamps_the_record_whatever_is_sent(pool: PgPool) {
    let roles = roles(pool).await;
    let supplying = |column: &str, value: &str| {
        insert()
            .replace("(charter_version", &format!("({column}, charter_version"))
            .replace("('v1.2.3'", &format!("({value}, 'v1.2.3'"))
    };
    let id = supplying("id", "7");
    let forced = id.replace("values", "overriding system value values");
    for sql in [
        &forced,
        &supplying("recorded_at", "'2001-01-01'"),
        &supplying("recorded_by", "'someone else'"),
    ] {
        let refused = raw(&roles.steward, sql).await.unwrap_err();
        assert_eq!(
            code(&refused).as_deref(),
            Some(PERMISSION_DENIED),
            "{refused}"
        );
    }
    // The database draws every id itself.
    let refused = raw(&roles.steward, &id).await.unwrap_err();
    assert_eq!(code(&refused).as_deref(), Some("428C9"), "{refused}");

    run(
        &roles.owner,
        "grant insert on geekofio.charter_in_force to geekofio_steward",
    )
    .await;
    let sql = insert()
        .replace(
            "(charter_version",
            "(recorded_at, recorded_by, charter_version",
        )
        .replace("('v1.2.3'", "('2001-01-01', 'someone else', 'v1.2.3'");
    raw(&roles.steward, &sql).await.unwrap();

    let (recent, by): (bool, String) = sqlx::query_as(
        "select recorded_at > now() - interval '1 minute' and recorded_at <= clock_timestamp(),
                recorded_by
           from geekofio.charter_in_force",
    )
    .fetch_one(&roles.owner)
    .await
    .unwrap();
    assert!(recent);
    assert_ne!(by, "someone else");
}

#[sqlx::test(migrations = false)]
async fn a_record_is_never_changed_or_removed(pool: PgPool) {
    let roles = roles(pool).await;
    charter::adopt(&roles.steward, &release("v1.2.3"))
        .await
        .unwrap();
    let auditor = session(&roles.owner, AS_AUDITOR).await;
    let replica = session(&roles.owner, "set session_replication_role = replica").await;

    for sql in [
        "update geekofio.charter_in_force set charter_version = 'v9.9.9'",
        "delete from geekofio.charter_in_force",
        "truncate geekofio.charter_in_force",
    ] {
        for session in [&roles.gateway, &roles.steward, &auditor] {
            let error = raw(session, sql).await.unwrap_err();
            assert_eq!(code(&error).as_deref(), Some(PERMISSION_DENIED), "{sql}");
        }
        for owner in [&roles.owner, &replica] {
            let error = raw(owner, sql).await.unwrap_err();
            assert_eq!(code(&error).as_deref(), Some(FINAL), "{sql}: {error}");
        }
    }
    assert_eq!(
        charter::in_force(&roles.gateway).await.unwrap(),
        recorded("v1.2.3")
    );
}

#[sqlx::test(migrations = false)]
async fn the_functions_and_triggers_are_fixed(pool: PgPool) {
    let roles = roles(pool).await;

    /// Name, definer, settings, owned by the migrator, grants to anyone else.
    type Function = (String, bool, Option<Vec<String>>, bool, i64);
    let functions: Vec<Function> = sqlx::query_as(
        "select proname::text, prosecdef, proconfig, proowner = current_user::regrole,
                (select count(*) from aclexplode(coalesce(proacl, acldefault('f', proowner)))
                  where grantee <> proowner)
           from pg_proc where pronamespace = 'geekofio'::regnamespace
            and starts_with(proname::text, 'charter_') order by 1",
    )
    .fetch_all(&roles.owner)
    .await
    .unwrap();
    let path = vec!["search_path=pg_catalog, pg_temp".to_owned()];
    // Only the one that locks the owner's row runs as the owner.
    let fixed = |name: &str, definer| (name.to_owned(), definer, Some(path.clone()), true, 0);
    assert_eq!(
        functions,
        [
            fixed("charter_in_force_allowed", false),
            fixed("charter_in_force_turn", true)
        ]
    );

    let triggers: Vec<(String, String)> = sqlx::query_as(
        "select tgname::text, tgenabled::text from pg_trigger
          where starts_with(tgname::text, 'charter_') order by 1",
    )
    .fetch_all(&roles.owner)
    .await
    .unwrap();
    assert_eq!(
        triggers,
        [
            "charter_in_force_allowed",
            "charter_in_force_is_final",
            "charter_in_force_turn"
        ]
        .map(|name| (name.to_owned(), "A".to_owned()))
    );
}

#[sqlx::test(migrations = false)]
async fn a_column_of_the_wrong_shape_or_missing_is_refused(pool: PgPool) {
    let roles = roles(pool).await;
    let cases = [
        ("'v1.2.3'", "'v1.2'", "charter_in_force_version"),
        (
            COMMIT,
            "decode(repeat('ab', 19), 'hex')",
            "charter_in_force_commit",
        ),
        (
            COMMIT,
            "decode(repeat('ab', 21), 'hex')",
            "charter_in_force_commit",
        ),
        (
            POLICIES,
            "decode(repeat('cd', 31), 'hex')",
            "charter_in_force_policies",
        ),
        (
            POLICIES,
            "decode(repeat('cd', 33), 'hex')",
            "charter_in_force_policies",
        ),
    ];
    for (good, bad, check) in cases {
        let error = raw(&roles.steward, &insert().replace(good, bad))
            .await
            .unwrap_err();
        assert_eq!(constraint(&error), Some(check), "{error}");
    }
    for good in ["'v1.2.3'", COMMIT, POLICIES] {
        let error = raw(&roles.steward, &insert().replace(good, "null"))
            .await
            .unwrap_err();
        assert_eq!(code(&error).as_deref(), Some("23502"), "{error}");
    }
    assert_eq!(rows(&roles.owner).await, 0);
    raw(&roles.steward, &insert()).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn the_database_and_the_store_agree_on_what_a_release_tag_is(pool: PgPool) {
    let roles = roles(pool).await;
    let tags = ["v0.0.0", "v1.2.3", "v10.20.30", "v999999999.0.0"];
    let others = [
        "",
        "v",
        "1.2.3",
        "V1.2.3",
        "vv1.2.3",
        "v1.2",
        "v1.2.3.4",
        "v1..3",
        "v01.2.3",
        "v1.02.3",
        "v1.2.00",
        "v1000000000.0.0",
        "v1.2.3-rc.1",
        "v1.2.3+build",
        "v1.2.3\n",
        " v1.2.3",
        "v+1.2.3",
        "v1.2.\u{663}",
    ];

    for version in tags {
        assert!(charter::is_release_tag(version), "{version:?}");
        charter::adopt(&roles.steward, &release(version))
            .await
            .unwrap();
    }
    for version in others {
        assert!(!charter::is_release_tag(version), "{version:?}");
        let refused = charter::adopt(&roles.steward, &release(version)).await;
        assert!(
            matches!(refused, Err(AdoptError::Version)),
            "{version:?}: {refused:?}"
        );
    }
    assert_eq!(rows(&roles.owner).await, 4);
}

#[sqlx::test(migrations = false)]
async fn a_record_that_cannot_be_read_is_an_error_and_never_none(pool: PgPool) {
    let roles = roles(pool).await;
    let denied = |read: Result<InForce, StoreError>| {
        assert!(
            matches!(&read, Err(StoreError::Database(e))
                if code(e).as_deref() == Some(PERMISSION_DENIED)),
            "{read:?}"
        );
    };
    run(
        &roles.owner,
        "revoke select (charter_version) on geekofio.charter_in_force from geekofio_gateway",
    )
    .await;
    denied(charter::in_force(&roles.gateway).await);

    run(
        &roles.owner,
        "alter table geekofio.charter_in_force rename to elsewhere",
    )
    .await;
    let read = charter::in_force(&roles.steward).await;
    assert!(matches!(read, Err(StoreError::Database(_))), "{read:?}");
}

async fn not_in_force(pool: PgPool, [breaking, version, commit, policies]: [&str; 4]) {
    broken_row(&pool, breaking, version, commit, policies).await;

    let read = charter::in_force(&pool).await;

    assert!(matches!(read, Err(StoreError::CharterRecord)), "{read:?}");
    let read = charter::record(&pool).await;
    assert!(matches!(read, Err(StoreError::CharterRecord)), "{read:?}");
}

#[sqlx::test(migrations = false)]
async fn a_row_with_no_recorder_is_not_a_record(pool: PgPool) {
    let roles = roles(pool).await;
    run(
        &roles.owner,
        "alter table geekofio.charter_in_force alter column recorded_by drop not null;
         alter table geekofio.charter_in_force disable trigger charter_in_force_allowed",
    )
    .await;
    let sql = insert()
        .replace("(charter_version", "(recorded_at, charter_version")
        .replace("('v1.2.3'", "(now(), 'v1.2.3'");
    raw(&roles.owner, &sql).await.unwrap();

    let read = charter::record(&roles.steward).await;

    assert!(matches!(read, Err(StoreError::CharterRecord)), "{read:?}");
}

#[sqlx::test(migrations = false)]
async fn a_row_with_no_release_tag_is_not_in_force(pool: PgPool) {
    not_in_force(pool, BROKEN[0]).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_with_no_version_is_not_in_force(pool: PgPool) {
    not_in_force(pool, BROKEN[1]).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_with_a_short_commit_is_not_in_force(pool: PgPool) {
    not_in_force(pool, BROKEN[2]).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_with_no_commit_is_not_in_force(pool: PgPool) {
    not_in_force(pool, BROKEN[3]).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_with_a_long_hash_is_not_in_force(pool: PgPool) {
    not_in_force(pool, BROKEN[4]).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_with_no_hash_is_not_in_force(pool: PgPool) {
    not_in_force(pool, BROKEN[5]).await;
}

#[sqlx::test(migrations = false)]
async fn a_look_alike_table_on_the_search_path_puts_nothing_in_force(pool: PgPool) {
    let roles = roles(pool).await;
    run(
        &roles.owner,
        "create table public.charter_in_force as
             select 1::int8 as id, 'v1.2.3'::text as charter_version,
                    decode(repeat('ab', 20), 'hex') as charter_commit,
                    decode(repeat('cd', 32), 'hex') as policies_sha256;
         grant select on public.charter_in_force to public",
    )
    .await;
    let shadowed = session(&roles.owner, "set search_path = public, pg_catalog").await;
    run(
        &shadowed,
        "create temp table charter_in_force as select * from public.charter_in_force;
         grant select on charter_in_force to public;
         set role geekofio_gateway",
    )
    .await;

    assert_eq!(charter::in_force(&shadowed).await.unwrap(), InForce::None);
}

#[sqlx::test(migrations = false)]
async fn a_write_gives_up_on_a_lock_held_too_long(pool: PgPool) {
    let roles = roles(pool).await;
    let mut held = roles.owner.begin().await.unwrap();
    sqlx::query("lock table geekofio.charter_in_force in exclusive mode")
        .execute(&mut *held)
        .await
        .unwrap();

    let refused = charter::adopt(&roles.steward, &release("v1.2.3")).await;

    assert!(matches!(refused, Err(AdoptError::Busy)), "{refused:?}");
    held.rollback().await.unwrap();
}

/// How many sessions of this database wait for a lock.
async fn waiting(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "select count(*) from pg_stat_activity
          where datname = current_database() and wait_event_type = 'Lock'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = false)]
async fn concurrent_adoptions_take_ids_in_the_order_they_commit(pool: PgPool) {
    let roles = roles(pool).await;
    let second = session(&roles.owner, "set role geekofio_steward").await;
    let mut first = roles.steward.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(insert()))
        .execute(&mut *first)
        .await
        .unwrap();

    let next = tokio::spawn(async move { charter::adopt(&second, &release("v2.0.0")).await });
    let mut tries = 0;
    while waiting(&roles.owner).await == 0 {
        assert!(!next.is_finished() && tries < 300, "it did not wait");
        tries += 1;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    first.commit().await.unwrap();
    next.await.unwrap().unwrap();

    let ids: Vec<(i64, String)> =
        sqlx::query_as("select id, charter_version from geekofio.charter_in_force order by id")
            .fetch_all(&roles.owner)
            .await
            .unwrap();
    assert_eq!(ids, [(1, "v1.2.3".to_owned()), (2, "v2.0.0".to_owned())]);
}

#[sqlx::test(migrations = false)]
async fn an_adoption_gives_up_on_one_that_does_not_commit(pool: PgPool) {
    let roles = roles(pool).await;
    let second = session(&roles.owner, "set role geekofio_steward").await;
    let mut first = roles.steward.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(insert()))
        .execute(&mut *first)
        .await
        .unwrap();

    let refused = charter::adopt(&second, &release("v2.0.0")).await;

    assert!(matches!(refused, Err(AdoptError::Busy)), "{refused:?}");
    first.rollback().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn no_role_but_the_owner_reaches_the_row_writers_take_turns_on(pool: PgPool) {
    let roles = roles(pool).await;
    let auditor = session(&roles.owner, AS_AUDITOR).await;

    for session in [&roles.gateway, &roles.steward, &auditor] {
        for sql in [
            "select * from geekofio.charter_in_force_gate",
            "select from geekofio.charter_in_force_gate for update",
            "lock table geekofio.charter_in_force_gate in access share mode",
            "lock table geekofio.charter_in_force_gate in exclusive mode",
            "insert into geekofio.charter_in_force_gate default values",
            "update geekofio.charter_in_force_gate set singleton = true",
            "delete from geekofio.charter_in_force_gate",
            "truncate geekofio.charter_in_force_gate",
        ] {
            let sql = format!("begin; {sql}; rollback");
            let error = raw(session, &sql).await.unwrap_err();
            assert_eq!(code(&error).as_deref(), Some(PERMISSION_DENIED), "{sql}");
            run(session, "rollback").await;
        }
    }
}

#[sqlx::test(migrations = false)]
async fn advisory_locks_held_by_the_gateway_delay_no_adoption(pool: PgPool) {
    let roles = roles(pool).await;
    let mut held = roles.gateway.begin().await.unwrap();
    for sql in [
        "select pg_advisory_xact_lock(hashtextextended('geekofio.charter_in_force', 0))",
        "select pg_advisory_xact_lock(hashtextextended('geekofio.charter_in_force_gate', 0))",
        "select pg_advisory_xact_lock('geekofio.charter_in_force'::regclass::oid::int8)",
        "select pg_advisory_xact_lock('geekofio.charter_in_force_gate'::regclass::oid::int8)",
    ] {
        sqlx::query(sql).execute(&mut *held).await.unwrap();
    }

    charter::adopt(&roles.steward, &release("v1.2.3"))
        .await
        .unwrap();

    held.rollback().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn with_no_row_to_take_turns_on_nothing_is_recorded(pool: PgPool) {
    let roles = roles(pool).await;
    run(&roles.owner, "delete from geekofio.charter_in_force_gate").await;

    let refused = charter::adopt(&roles.steward, &release("v1.2.3")).await;

    assert!(
        matches!(&refused, Err(AdoptError::Database(e))
            if e.as_database_error().and_then(|e| e.constraint())
                == Some("charter_in_force_gate_missing")),
        "{refused:?}"
    );
    assert_eq!(rows(&roles.owner).await, 0);
}
