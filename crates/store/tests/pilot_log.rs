//! The log's entry for the end of the pilot.

mod common;
#[path = "common/pilot.rs"]
mod record;

use common::audit::{append, assert_sound, count, try_append};
use common::{LAPSED, code, run};
use geekofio_gateway::Decision;
use geekofio_store::{StoreError, audit, pilot, stop};
use record::{ALL, PERMISSION_DENIED, broken_row, constraint, raw, roles};
use sqlx::PgPool;

const END_PILOT: &str = r#"Geekofio::Action::"endPilot""#;
const PILOT: &str = r#"Geekofio::Pilot::"pilot""#;
const ENDED: &str = r#"Geekofio::Action::"endPilot" Geekofio::Pilot::"pilot" 0 allow"#;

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

fn ends(log: &[String]) -> usize {
    log.iter().filter(|line| *line == ENDED).count()
}

#[sqlx::test(migrations = false)]
async fn the_next_append_logs_the_end_once_after_the_stops(pool: PgPool) {
    let roles = roles(pool).await;
    append(&roles.gateway).await;
    pilot::end(&roles.steward, ALL).await.unwrap();
    stop::stop(&roles.steward, None).await.unwrap();
    assert_eq!(count(&roles.owner).await, 1);

    let decided = append(&roles.gateway).await;
    append(&roles.gateway).await;

    assert_eq!(decided.sequence, 3);
    let log = log(&roles.owner).await;
    assert!(log[1].contains("stopSystem"), "{log:?}");
    assert_eq!(log[2], ENDED);
    assert_eq!(ends(&log), 1);
    assert_eq!(assert_sound(&roles.gateway).await.count, 5);
    // The time of the act and no text.
    let context: String =
        sqlx::query_scalar("select context::text from geekofio.audit_entry where sequence = 2")
            .fetch_one(&roles.owner)
            .await
            .unwrap();
    let at: i64 = sqlx::query_scalar(
        "select (extract(epoch from ended_at) * 1000000)::int8 from geekofio.pilot_end",
    )
    .fetch_one(&roles.owner)
    .await
    .unwrap();
    assert_eq!(
        context,
        format!(r#"[[null,"record",1],["atMicros","long",{at}]]"#)
    );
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
         select coalesce(max(sequence) + 1, 0), 1, {chain}, '{END_PILOT}', '{resource}',
                '[[null,\"record\",0]]', '{outcome}', {denial},
                coalesce((select hash from geekofio.audit_entry order by sequence desc limit 1),
                         decode(repeat('00', 32), 'hex')),
                sha256('')
           from geekofio.audit_entry"
    );
    raw(pool, &sql).await
}

#[sqlx::test(migrations = false)]
async fn only_the_stewards_act_is_held_to_one_entry(pool: PgPool) {
    let roles = roles(pool).await;
    for (chain, outcome) in [
        ("array['a']", "allow"),
        ("array['a']", "allow"),
        ("'{}'", "deny"),
        ("'{}'", "deny"),
        ("'{}'", "allow"),
    ] {
        entry(&roles.owner, chain, PILOT, outcome).await.unwrap();
    }

    let error = entry(&roles.owner, "'{}'", "other", "allow")
        .await
        .unwrap_err();

    assert_eq!(
        constraint(&error),
        Some("audit_entry_one_pilot_end"),
        "{error}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_request_under_the_same_name_leaves_the_record_to_be_logged(pool: PgPool) {
    let roles = roles(pool).await;
    // One has an agent's chain and is allowed, the other has none and is refused.
    for (chain, decision) in [(&["a"][..], Decision::Allow), (&[][..], LAPSED)] {
        let mut case = common::audit::case::Case::new(chain);
        case.action = END_PILOT.parse().unwrap();
        case.resource = PILOT.parse().unwrap();
        let request = common::audit::request(&case);
        audit::append(&roles.gateway, &request, &decision)
            .await
            .unwrap();
    }
    pilot::end(&roles.steward, ALL).await.unwrap();

    append(&roles.gateway).await;

    let log = log(&roles.owner).await;
    assert_eq!(ends(&log), 1, "{log:?}");
}

#[sqlx::test(migrations = false)]
async fn a_record_the_log_cannot_read_stops_the_log(pool: PgPool) {
    let roles = roles(pool).await;
    run(
        &roles.owner,
        "revoke select on geekofio.pilot_end from geekofio_gateway",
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

#[sqlx::test(migrations = false)]
async fn a_row_with_no_time_stops_the_log(pool: PgPool) {
    let breaking = "alter table geekofio.pilot_end alter column ended_at drop not null";
    broken_row(&pool, breaking, "null", "true").await;

    let refused = try_append(&pool).await;

    assert!(
        matches!(refused, Err(StoreError::Database(_))),
        "{refused:?}"
    );
    assert_eq!(count(&pool).await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_row_with_a_time_that_cannot_be_held_stops_the_log(pool: PgPool) {
    broken_row(&pool, "select 1", "'1960-01-01'", "true").await;

    let refused = try_append(&pool).await;

    assert!(matches!(refused, Err(StoreError::Time)), "{refused:?}");
    assert_eq!(count(&pool).await, 0);
}

/// A row the reader rejects is never logged as an end.
async fn stops_the_log_unlogged(pool: PgPool, breaking: &str, entity: &str) {
    broken_row(&pool, breaking, "now()", entity).await;

    let refused = try_append(&pool).await;

    assert!(
        matches!(refused, Err(StoreError::PilotRecord)),
        "{refused:?}"
    );
    assert_eq!(count(&pool).await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_row_with_a_false_gate_stops_the_log(pool: PgPool) {
    let breaking = "alter table geekofio.pilot_end drop constraint pilot_end_entity_exists";
    stops_the_log_unlogged(pool, breaking, "false").await;
}

#[sqlx::test(migrations = false)]
async fn a_row_with_a_null_gate_stops_the_log(pool: PgPool) {
    let breaking = "alter table geekofio.pilot_end alter column legal_entity_exists drop not null";
    stops_the_log_unlogged(pool, breaking, "null").await;
}
