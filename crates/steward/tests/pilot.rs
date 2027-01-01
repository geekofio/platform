//! `pilot status` and `pilot end`.

mod common;

use common::store::approval::AS_GATEWAY;
use common::*;
use geekofio_steward::UNTRUSTED;
use geekofio_store::pilot::{self, Pilot};
use sqlx::PgPool;

const FLAGS: [&str; 4] = [
    "--legal-entity-exists",
    "--insured",
    "--can-lawfully-employ",
    "--results-published",
];
const GATES: &str = "pilot end: record that the pilot has ended, confirming\n  \
    --legal-entity-exists: a legal entity exists\n  \
    --insured: it is insured\n  \
    --can-lawfully-employ: it can lawfully employ where its workers are, directly or through an \
    employer of record\n  \
    --results-published: the pilot's results against the measures in charter 5.7 are published, \
    pass or fail\n\
    This cannot be undone. Recording it changes no permission today, because nothing is gated on \
    the record yet. A later version may permit agents real payments, contracts and outside \
    messages once it is recorded.\n";
const NOT_ENDED: &str = "the pilot has not ended\n";

fn end<'a>(flags: &[&'a str]) -> Vec<&'a str> {
    [&["pilot", "end"][..], flags].concat()
}

async fn still_running(pool: &PgPool) {
    assert_eq!(pilot::ended(pool).await.unwrap(), Pilot::Running);
}

/// Every flag but `missing`, with `--yes`, is refused and names it.
async fn refused_without(pool: PgPool, missing: &str) {
    migrate(&pool).await;
    let mut flags: Vec<&str> = FLAGS.into_iter().filter(|flag| *flag != missing).collect();
    flags.push("--yes");

    let output = refused(&pool, &end(&flags), "nothing was written").await;

    let why = format!("still missing {missing}\n");
    assert!(output.err.ends_with(&why), "{output:?}");
    // The plain words are unwrapped with no terminal.
    assert_eq!(output.out, GATES);
    still_running(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn without_the_legal_entity_flag_nothing_is_recorded(pool: PgPool) {
    refused_without(pool, "--legal-entity-exists").await;
}

#[sqlx::test(migrations = false)]
async fn without_the_insured_flag_nothing_is_recorded(pool: PgPool) {
    refused_without(pool, "--insured").await;
}

#[sqlx::test(migrations = false)]
async fn without_the_employ_flag_nothing_is_recorded(pool: PgPool) {
    refused_without(pool, "--can-lawfully-employ").await;
}

#[sqlx::test(migrations = false)]
async fn without_the_results_flag_nothing_is_recorded(pool: PgPool) {
    refused_without(pool, "--results-published").await;
}

#[sqlx::test(migrations = false)]
async fn without_yes_nothing_is_recorded(pool: PgPool) {
    migrate(&pool).await;

    let output = refused(&pool, &end(&FLAGS), "add --yes").await;

    assert_eq!(output.out, GATES);
    still_running(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn with_all_four_and_yes_the_end_is_recorded_and_status_says_so(pool: PgPool) {
    migrate(&pool).await;
    assert_eq!(done(&pool, &["pilot", "status"]).await, NOT_ENDED);

    let out = done(&pool, &end(&[&FLAGS[..], &["--yes"]].concat())).await;

    assert_eq!(out, format!("{GATES}sending\ndone. the pilot has ended.\n"));
    let (at, by): (String, String) = sqlx::query_as(
        "select to_char(ended_at at time zone 'UTC', 'YYYY-MM-DD HH24:MI:SS') || ' UTC', ended_by
           from geekofio.pilot_end",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let recorded = format!("the pilot ended: recorded {at} by {by}\n");
    assert_eq!(done(&pool, &["pilot", "status"]).await, recorded);

    let again = end(&[&FLAGS[..], &["--yes"]].concat());
    let output = refused(&pool, &again, "already recorded").await;
    assert_eq!(output.out, recorded);
}

#[sqlx::test(migrations = false)]
async fn a_record_that_cannot_be_read_is_not_called_either_way(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "revoke select on geekofio.pilot_end from geekofio_steward",
    )
    .await;
    let all = end(&[&FLAGS[..], &["--yes"]].concat());

    for line in [&["pilot", "status"][..], &all] {
        let output = untrusted(&pool, line, "permission denied").await;
        assert_eq!(output.out, "", "{output:?}");
    }
    still_running(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn the_gateways_role_is_not_let_run_it(pool: PgPool) {
    migrate(&pool).await;
    let all = end(&[&FLAGS[..], &["--yes"]].concat());

    let output = tool_with(AS_GATEWAY, &url(&pool), &all).await;

    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(output.err.contains("not geekofio_steward"), "{output:?}");
    still_running(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn the_help_says_what_each_flag_confirms(pool: PgPool) {
    let help = done(&pool, &["pilot", "end", "--help"]).await;
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");

    for confirmed in [
        "Confirm that a legal entity exists.",
        "Confirm that it is insured.",
        "Confirm that it can lawfully employ where its workers are, directly or through an \
         employer of record.",
        "Confirm that the pilot's results against the measures in charter 5.7 are published, pass \
         or fail.",
        "This cannot be undone.",
        "Recording it changes no permission today, because nothing is gated on the record yet.",
        "--yes",
    ] {
        assert!(help.contains(confirmed), "{confirmed}: {help}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_test_instances_store_records_no_end_of_the_pilot(pool: PgPool) {
    migrate(&pool).await;
    geekofio_store::instance::mark(&pool).await.unwrap();
    let mut flags = FLAGS.to_vec();
    flags.push("--yes");

    let output = refused(&pool, &end(&flags), "a test instance's").await;

    assert_eq!(output.out, "");
    still_running(&pool).await;
}
