//! The mark of a test instance's store: set only by the owner, only on a new store, for good.

#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::SystemTime;

use books::{CHECK_VIOLATION, denied, refused};
use common::any::agents;
use common::approval::{file, publish, roles, uid};
use common::audit::append;
use common::{DAY, check_in, code, migrate, run, session};
use geekofio_store::action::{self, Caller, Key};
use geekofio_store::charter::{self, Release};
use geekofio_store::pilot::{self, Confirmations, EndError};
use geekofio_store::{StoreError, instance, stop, text};
use sqlx::PgPool;

const AS_HOLDER: &str = "set role geekofio_role_holder";
const RESTRICT_VIOLATION: &str = "23001";
const UNIQUE_VIOLATION: &str = "23505";
const PERMISSION_DENIED: &str = "42501";
const MARK: &str = "insert into geekofio.test_instance default values";
const END: &str = "
    insert into geekofio.pilot_end
        (legal_entity_exists, insured, may_lawfully_employ, results_published)
    values (true, true, true, true)
";
const NOT_ON_A_TEST_STORE: &str = "pilot_end_not_on_a_test_instance";

async fn marks(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.test_instance")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_new_store_is_marked_by_its_owner_and_read_by_the_gateway(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    assert!(!instance::is_test(&gateway).await.unwrap());

    instance::mark(&pool).await.unwrap();

    assert!(instance::is_test(&gateway).await.unwrap());
    assert!(instance::is_test(&steward).await.unwrap());
    let holder = session(&pool, AS_HOLDER).await;
    let read = instance::is_test(&holder).await;
    assert!(
        matches!(&read, Err(StoreError::Database(e)) if code(e).as_deref() == Some(PERMISSION_DENIED)),
        "{read:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn no_application_role_marks_a_store_even_with_a_mistaken_grant(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let holder = session(&pool, AS_HOLDER).await;
    for role in [&gateway, &steward, &holder] {
        denied(role, MARK).await;
    }

    run(
        &pool,
        "grant usage on schema geekofio to geekofio_role_holder;
         grant insert on geekofio.test_instance
             to geekofio_gateway, geekofio_steward, geekofio_role_holder",
    )
    .await;
    for role in [&gateway, &steward, &holder] {
        refused(
            role,
            MARK,
            PERMISSION_DENIED,
            Some("test_instance_by_the_owner"),
        )
        .await;
    }
    assert_eq!(marks(&pool).await, 0);
}

#[sqlx::test(migrations = false)]
async fn the_mark_is_never_changed_removed_or_repeated(pool: PgPool) {
    migrate(&pool).await;
    instance::mark(&pool).await.unwrap();
    for sql in [
        "update geekofio.test_instance set marked_at = now()",
        "delete from geekofio.test_instance",
        "truncate geekofio.test_instance",
        "set session_replication_role = replica; delete from geekofio.test_instance",
    ] {
        let error = sqlx::raw_sql(sql).execute(&pool).await.expect_err(sql);
        assert_eq!(code(&error).as_deref(), Some(RESTRICT_VIOLATION), "{sql}");
    }
    run(&pool, "reset session_replication_role").await;
    refused(&pool, MARK, UNIQUE_VIOLATION, Some("test_instance_once")).await;
    refused(
        &pool,
        "insert into geekofio.test_instance (singleton) values (false)",
        CHECK_VIOLATION,
        Some("test_instance_single"),
    )
    .await;
    assert_eq!(marks(&pool).await, 1);
}

async fn assert_not_marked(pool: &PgPool) {
    refused(
        pool,
        MARK,
        CHECK_VIOLATION,
        Some("test_instance_on_a_new_store"),
    )
    .await;
    let marked = instance::mark(pool).await;
    assert!(matches!(marked, Err(StoreError::Database(_))), "{marked:?}");
    assert_eq!(marks(pool).await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_store_with_a_check_in_is_not_marked(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    assert_not_marked(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_store_with_a_stop_is_not_marked(pool: PgPool) {
    migrate(&pool).await;
    stop::stop(&pool, None).await.unwrap();
    assert_not_marked(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_store_with_a_spending_cap_is_not_marked(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "insert into geekofio.spending_cap (micros) values (0)",
    )
    .await;
    assert_not_marked(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_store_with_an_agent_is_not_marked(pool: PgPool) {
    migrate(&pool).await;
    let expires = SystemTime::now() + DAY;
    agents::create_root(&pool, &uid("Agent", "a"), false, expires)
        .await
        .unwrap();
    assert_not_marked(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_store_with_a_log_entry_is_not_marked(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, _) = roles(&pool).await;
    append(&gateway).await;
    assert_not_marked(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_store_with_a_request_is_not_marked(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, _) = roles(&pool).await;
    file(&gateway, &publish()).await;
    assert_not_marked(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_store_with_an_action_is_not_marked(pool: PgPool) {
    migrate(&pool).await;
    let (_, steward) = roles(&pool).await;
    let key = Key::new("first").unwrap();
    let _ = action::begin(&steward, Caller::Steward, &key, &[0; 32])
        .await
        .unwrap();
    assert_not_marked(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_store_with_a_kept_text_is_not_marked(pool: PgPool) {
    migrate(&pool).await;
    text::keep(&pool, "words").await.unwrap();
    assert_not_marked(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_store_with_a_registered_kind_is_not_marked(pool: PgPool) {
    migrate(&pool).await;
    common::any::seed(&pool).await;
    assert_not_marked(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_store_with_a_charter_adopted_is_not_marked(pool: PgPool) {
    migrate(&pool).await;
    let (_, steward) = roles(&pool).await;
    let release = Release {
        version: "v1.2.3".to_owned(),
        commit: [1; 20],
        policies: [2; 32],
    };
    charter::adopt(&steward, &release).await.unwrap();
    assert_not_marked(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_store_whose_pilot_has_ended_is_not_marked(pool: PgPool) {
    migrate(&pool).await;
    let (_, steward) = roles(&pool).await;
    let all = Confirmations {
        legal_entity_exists: true,
        insured: true,
        may_lawfully_employ: true,
        results_published: true,
    };
    pilot::end(&steward, all).await.unwrap();
    assert_not_marked(&pool).await;
}

// A snapshot taken before the locks would not see a write that has committed since.
#[sqlx::test(migrations = false)]
async fn the_mark_is_set_at_read_committed_only(pool: PgPool) {
    migrate(&pool).await;
    for level in ["repeatable read", "serializable"] {
        let mut marking = pool.begin().await.unwrap();
        let begin = format!("set transaction isolation level {level}; select 1");
        sqlx::raw_sql(sqlx::AssertSqlSafe(begin))
            .execute(&mut *marking)
            .await
            .unwrap();
        check_in(&pool, DAY).await;
        let error = sqlx::query(MARK)
            .execute(&mut *marking)
            .await
            .expect_err(level);
        let named = error.as_database_error().and_then(|e| e.constraint());
        assert_eq!(
            named,
            Some("test_instance_read_committed"),
            "{level}: {error}"
        );
    }
    assert_eq!(marks(&pool).await, 0);
}

const ALL: Confirmations = Confirmations {
    legal_entity_exists: true,
    insured: true,
    may_lawfully_employ: true,
    results_published: true,
};

async fn ends(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.pilot_end")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Waits for a session of this database to wait for a lock.
async fn until_one_waits(pool: &PgPool) {
    for _ in 0..500 {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity
              where datname = current_database() and wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("nothing waited");
}

#[sqlx::test(migrations = false)]
async fn a_test_instances_store_takes_no_end_of_the_pilot_from_the_steward(pool: PgPool) {
    migrate(&pool).await;
    instance::mark(&pool).await.unwrap();
    let (_, steward) = roles(&pool).await;
    refused(&steward, END, CHECK_VIOLATION, Some(NOT_ON_A_TEST_STORE)).await;
    let ended = pilot::end(&steward, ALL).await;
    assert!(matches!(ended, Err(EndError::TestInstance)), "{ended:?}");
    // A session that skips ordinary triggers does not skip this one.
    let replica =
        format!("set session_replication_role = replica; set role geekofio_steward; {END}");
    let mut session = pool.acquire().await.unwrap().detach();
    let error = sqlx::raw_sql(sqlx::AssertSqlSafe(replica))
        .execute(&mut session)
        .await
        .expect_err("ended");
    assert_eq!(code(&error).as_deref(), Some(CHECK_VIOLATION), "{error}");
    assert_eq!(ends(&pool).await, 0);
}

#[sqlx::test(migrations = false)]
async fn an_end_asked_for_while_the_mark_is_being_set_is_refused(pool: PgPool) {
    migrate(&pool).await;
    let (_, steward) = roles(&pool).await;
    let mut marking = pool.begin().await.unwrap();
    sqlx::query(MARK).execute(&mut *marking).await.unwrap();

    let ending = tokio::spawn(async move { pilot::end(&steward, ALL).await });
    until_one_waits(&pool).await;
    marking.commit().await.unwrap();

    let ended = ending.await.unwrap();
    assert!(ended.is_err(), "{ended:?}");
    assert_eq!((marks(&pool).await, ends(&pool).await), (1, 0));
}

#[sqlx::test(migrations = false)]
async fn a_mark_asked_for_while_the_pilot_is_being_ended_is_refused(pool: PgPool) {
    migrate(&pool).await;
    let (_, steward) = roles(&pool).await;
    let mut ending = steward.begin().await.unwrap();
    sqlx::query(END).execute(&mut *ending).await.unwrap();

    let owner = pool.clone();
    let marking = tokio::spawn(async move { instance::mark(&owner).await });
    until_one_waits(&pool).await;
    ending.commit().await.unwrap();

    let marked = marking.await.unwrap();
    assert!(marked.is_err(), "{marked:?}");
    assert_eq!((marks(&pool).await, ends(&pool).await), (0, 1));
}

// A snapshot taken before the mark committed would not see it.
#[sqlx::test(migrations = false)]
async fn the_pilot_is_ended_at_read_committed_only(pool: PgPool) {
    migrate(&pool).await;
    let (_, steward) = roles(&pool).await;
    let mut ending = steward.begin().await.unwrap();
    sqlx::raw_sql("set transaction isolation level repeatable read; select 1")
        .execute(&mut *ending)
        .await
        .unwrap();
    instance::mark(&pool).await.unwrap();
    let error = sqlx::query(END)
        .execute(&mut *ending)
        .await
        .expect_err("ended");
    let named = error.as_database_error().and_then(|e| e.constraint());
    assert_eq!(named, Some("pilot_end_read_committed"), "{error}");
}
