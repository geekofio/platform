//! The log's entry for each record of the charter in force.

#[path = "common/adoption.rs"]
mod adoption;
mod common;
#[path = "common/pilot.rs"]
mod record;

use adoption::{BROKEN, BY_HAND, broken_row, release};
use common::audit::{append, assert_sound, count, try_append};
use common::{LAPSED, code, migrate, run};
use geekofio_gateway::Decision;
use geekofio_store::{StoreError, audit, charter, pilot, stop};
use record::{ALL, PERMISSION_DENIED, constraint, raw, roles};
use sqlx::PgPool;

const ADOPT: &str = r#"Geekofio::Action::"adoptCharterVersion""#;

fn adopted(id: i64) -> String {
    format!(r#"{ADOPT} Geekofio::CharterAdoption::"{id}" 0 allow"#)
}

/// Each entry's action, resource, chain length and outcome.
async fn log(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "select concat_ws(' ', action, resource, cardinality(chain)::text, outcome)
           from geekofio.audit_entry order by sequence",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn context(pool: &PgPool, sequence: i64) -> String {
    sqlx::query_scalar("select context::text from geekofio.audit_entry where sequence = $1")
        .bind(sequence)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn each_record_is_logged_once_at_the_next_append(pool: PgPool) {
    let roles = roles(pool).await;
    append(&roles.gateway).await;
    let mut first = release("v1.2.3");
    first.commit = [0x01; 20];
    first.policies = [0xf0; 32];
    charter::adopt(&roles.steward, &first).await.unwrap();
    charter::adopt(&roles.steward, &release("v2.0.0"))
        .await
        .unwrap();
    assert_eq!(count(&roles.owner).await, 1);

    let decided = append(&roles.gateway).await;
    append(&roles.gateway).await;

    assert_eq!(decided.sequence, 3);
    let log_now = log(&roles.owner).await;
    assert_eq!(log_now[1..3], [adopted(1), adopted(2)]);
    assert_eq!(assert_sound(&roles.gateway).await.count, 5);
    // The time, the version, the commit and the hash, and no name.
    let times: Vec<i64> = sqlx::query_scalar(
        "select (extract(epoch from recorded_at) * 1000000)::int8
           from geekofio.charter_in_force order by id",
    )
    .fetch_all(&roles.owner)
    .await
    .unwrap();
    let expected = |at: i64, commit: &str, policies: &str, version: &str| {
        format!(
            r#"[[null,"record",4],["atMicros","long",{at}],["commit","string","{commit}"],["policiesSha256","string","{policies}"],["version","string","{version}"]]"#
        )
    };
    assert_eq!(
        context(&roles.owner, 1).await,
        expected(times[0], &"01".repeat(20), &"f0".repeat(32), "v1.2.3")
    );
    assert_eq!(
        context(&roles.owner, 2).await,
        expected(times[1], &"ab".repeat(20), &"cd".repeat(32), "v2.0.0")
    );

    charter::adopt(&roles.steward, &release("v2.0.0"))
        .await
        .unwrap();
    append(&roles.gateway).await;
    let log = log(&roles.owner).await;
    assert_eq!(log[5], adopted(3), "{log:?}");
    assert_eq!(assert_sound(&roles.gateway).await.count, 7);
}

#[sqlx::test(migrations = false)]
async fn adoptions_follow_the_stops_and_the_pilots_end(pool: PgPool) {
    let roles = roles(pool).await;
    charter::adopt(&roles.steward, &release("v1.2.3"))
        .await
        .unwrap();
    pilot::end(&roles.steward, ALL).await.unwrap();
    stop::stop(&roles.steward, None).await.unwrap();

    append(&roles.gateway).await;

    let log = log(&roles.owner).await;
    assert!(log[0].contains("stopSystem"), "{log:?}");
    assert!(log[1].contains("endPilot"), "{log:?}");
    assert_eq!(log[2], adopted(1), "{log:?}");
}

#[sqlx::test(migrations = false)]
async fn adoptions_are_logged_in_the_order_of_their_ids(pool: PgPool) {
    let roles = roles(pool).await;
    run(&roles.owner, BY_HAND).await;
    // Stored in the other order.
    for id in [2, 1] {
        let sql = format!(
            "insert into geekofio.charter_in_force
                (id, recorded_at, recorded_by, charter_version, charter_commit, policies_sha256)
             overriding system value
             values ({id}, now(), 'x', 'v1.0.{id}', {}, {})",
            adoption::COMMIT,
            adoption::POLICIES
        );
        raw(&roles.owner, &sql).await.unwrap();
    }

    append(&roles.gateway).await;

    assert_eq!(log(&roles.owner).await[..2], [adopted(1), adopted(2)]);
}

/// An entry under the act's name, linked into the chain as any writer must link it.
async fn entry(
    pool: &PgPool,
    chain: &str,
    resource: &str,
    outcome: &str,
) -> Result<(), sqlx::Error> {
    let denial = if outcome == "deny" {
        "'not_permitted', ''::bytea"
    } else {
        "null, null"
    };
    let sql = format!(
        "insert into geekofio.audit_entry
            (sequence, time_micros, chain, action, resource, context, outcome, reason, detail,
             previous_hash, hash)
         select coalesce(max(sequence) + 1, 0), 1, {chain}, '{ADOPT}', '{resource}',
                '[[null,\"record\",0]]', '{outcome}', {denial},
                coalesce((select hash from geekofio.audit_entry order by sequence desc limit 1),
                         decode(repeat('00', 32), 'hex')),
                sha256('')
           from geekofio.audit_entry"
    );
    raw(pool, &sql).await
}

#[sqlx::test(migrations = false)]
async fn only_a_persons_act_is_held_to_one_entry_for_each_row(pool: PgPool) {
    let roles = roles(pool).await;
    for (chain, resource, outcome) in [
        ("array['a']", "one", "allow"),
        ("array['a']", "one", "allow"),
        ("'{}'", "one", "deny"),
        ("'{}'", "one", "deny"),
        ("'{}'", "one", "allow"),
        ("'{}'", "two", "allow"),
    ] {
        entry(&roles.owner, chain, resource, outcome).await.unwrap();
    }

    let error = entry(&roles.owner, "'{}'", "one", "allow")
        .await
        .unwrap_err();

    assert_eq!(
        constraint(&error),
        Some("audit_entry_one_charter_adoption"),
        "{error}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_request_under_the_same_name_leaves_the_record_to_be_logged(pool: PgPool) {
    let roles = roles(pool).await;
    // One has an agent's chain and is allowed, the other has none and is refused.
    for (chain, decision) in [(&["a"][..], Decision::Allow), (&[][..], LAPSED)] {
        let mut case = common::audit::case::Case::new(chain);
        case.action = ADOPT.parse().unwrap();
        case.resource = r#"Geekofio::CharterAdoption::"1""#.parse().unwrap();
        let request = common::audit::request(&case);
        audit::append(&roles.gateway, &request, &decision)
            .await
            .unwrap();
    }
    charter::adopt(&roles.steward, &release("v1.2.3"))
        .await
        .unwrap();

    append(&roles.gateway).await;

    let log = log(&roles.owner).await;
    let logged = log.iter().filter(|line| **line == adopted(1)).count();
    assert_eq!(logged, 1, "{log:?}");
}

#[sqlx::test(migrations = false)]
async fn a_record_the_log_cannot_read_stops_the_log(pool: PgPool) {
    let roles = roles(pool).await;
    run(
        &roles.owner,
        "revoke select (policies_sha256) on geekofio.charter_in_force from geekofio_gateway",
    )
    .await;

    let refused = try_append(&roles.gateway).await;

    assert!(
        matches!(&refused, Err(StoreError::Database(e))
            if code(e).as_deref() == Some(PERMISSION_DENIED)),
        "{refused:?}"
    );
    assert_eq!(count(&roles.owner).await, 0);
}

async fn stops_the_log(pool: PgPool, [breaking, version, commit, policies]: [&str; 4]) {
    broken_row(&pool, breaking, version, commit, policies).await;

    let refused = try_append(&pool).await;

    assert!(
        matches!(refused, Err(StoreError::CharterRecord)),
        "{refused:?}"
    );
    assert_eq!(count(&pool).await, 0);
}

/// A sound release whose time is `at`, which only a broken schema or a hand can write.
async fn timed_row(pool: &PgPool, breaking: &str, at: &str) -> Result<(), StoreError> {
    migrate(pool).await;
    run(pool, BY_HAND).await;
    raw(pool, breaking).await.unwrap();
    let sql = format!(
        "insert into geekofio.charter_in_force
            (recorded_at, recorded_by, charter_version, charter_commit, policies_sha256)
         values ({at}, 'x', 'v1.2.3', {}, {})",
        adoption::COMMIT,
        adoption::POLICIES
    );
    raw(pool, &sql).await.unwrap();
    let refused = try_append(pool).await.map(drop);
    assert_eq!(count(pool).await, 0);
    refused
}

#[sqlx::test(migrations = false)]
async fn a_row_with_no_time_stops_the_log(pool: PgPool) {
    let breaking = "alter table geekofio.charter_in_force alter column recorded_at drop not null";

    let refused = timed_row(&pool, breaking, "null").await;

    assert!(
        matches!(refused, Err(StoreError::Database(_))),
        "{refused:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_row_with_a_time_that_cannot_be_held_stops_the_log(pool: PgPool) {
    let refused = timed_row(&pool, "select 1", "'1960-01-01'").await;

    assert!(matches!(refused, Err(StoreError::Time)), "{refused:?}");
}

#[sqlx::test(migrations = false)]
async fn a_row_with_no_release_tag_stops_the_log(pool: PgPool) {
    stops_the_log(pool, BROKEN[0]).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_with_no_version_stops_the_log(pool: PgPool) {
    stops_the_log(pool, BROKEN[1]).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_with_a_short_commit_stops_the_log(pool: PgPool) {
    stops_the_log(pool, BROKEN[2]).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_with_no_commit_stops_the_log(pool: PgPool) {
    stops_the_log(pool, BROKEN[3]).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_with_a_long_hash_stops_the_log(pool: PgPool) {
    stops_the_log(pool, BROKEN[4]).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_with_no_hash_stops_the_log(pool: PgPool) {
    stops_the_log(pool, BROKEN[5]).await;
}
