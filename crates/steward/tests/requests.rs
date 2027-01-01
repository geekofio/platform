//! Showing and deciding requests, filed as the gateway files them.

mod common;

use common::store::approval::*;
use common::*;
use geekofio_store::approval::{Claim, RequestId};
use geekofio_store::stop;
use sqlx::{AssertSqlSafe, PgPool};

async fn setup(pool: &PgPool) -> PgPool {
    migrate(pool).await;
    session(pool, AS_GATEWAY).await
}

async fn digest(pool: &PgPool, id: &str) -> String {
    let out = done(pool, &["show", id, "--full"]).await;
    value(&out, "  digest    ").to_owned()
}

/// A row no `approval::request` would write, as the gateway's role can write it.
async fn planted(gateway: &PgPool, context: &str) -> String {
    let sql = format!(
        "insert into geekofio.approval_request
             (expires_at, chain, action, resource, context, digest)
         values (now() + interval '1 day', array['a'], 'b', 'c', '{context}',
                 decode(repeat('00', 32), 'hex'))
         returning id"
    );
    let id: i64 = sqlx::query_scalar(AssertSqlSafe(sql))
        .fetch_one(gateway)
        .await
        .unwrap();
    id.to_string()
}

#[sqlx::test(migrations = false)]
async fn a_request_is_shown_whole(pool: PgPool) {
    let gateway = setup(&pool).await;
    assert_eq!(done(&pool, &["pending"]).await, "0 waiting\n");
    let first = file(&gateway, &publish()).await;
    let second = file(&gateway, &publish()).await;
    let filed = digest_of(&pool, first).await;
    let hex: String = filed.iter().map(|byte| format!("{byte:02x}")).collect();

    let out = done(&pool, &["pending"]).await;
    assert!(out.starts_with("2 waiting\n\n"), "{out}");
    let one = format!("request {}  intact\n", first.0);
    let two = format!("request {}  intact\n", second.0);
    assert!(out.find(&one).unwrap() < out.find(&two).unwrap(), "{out}");
    for expected in [
        r#"  chain     | Geekofio::Agent::"root""#,
        r#"    then    | Geekofio::Agent::"worker""#,
        r#"  action    | Geekofio::Action::"publishExport""#,
        r#"  resource  | Geekofio::Export::"q3""#,
        r#""note": "quarterly""#,
        "  filed     2",
        "  expires   2",
        &format!("  digest    {hex}\n"),
    ] {
        assert!(out.contains(expected), "{expected:?} not in {out}");
    }

    let shown = done(&pool, &["show", &first.0.to_string()]).await;
    assert!(shown.starts_with(&one) && !shown.contains(&two), "{shown}");
}

#[sqlx::test(migrations = false)]
async fn an_approval_is_one_the_gateway_can_claim(pool: PgPool) {
    let gateway = setup(&pool).await;
    let id = file(&gateway, &publish()).await;
    let text = id.0.to_string();
    let digest = digest(&pool, &text).await;
    let out = done(&pool, &["approve", &text, "--digest", &digest, "--yes"]).await;
    assert!(out.contains(&format!("approve request {text}\n")), "{out}");
    let decided = format!("approved request {text}, digest {digest}\n");
    assert!(out.ends_with(&decided), "{out}");
    let claim = claim(&gateway, id, &publish()).await;
    assert!(matches!(claim, Claim::Approved), "{claim:?}");
}

#[sqlx::test(migrations = false)]
async fn a_refusal_is_not(pool: PgPool) {
    let gateway = setup(&pool).await;
    let id = file(&gateway, &publish()).await;
    let text = id.0.to_string();
    let digest = digest(&pool, &text).await;
    let out = done(&pool, &["refuse", &text, "--digest", &digest, "--yes"]).await;
    assert!(out.contains(&format!("refuse request {text}\n")), "{out}");
    let decided = format!("refused request {text}, digest {digest}\n");
    assert!(out.ends_with(&decided), "{out}");
    let claim = claim(&gateway, id, &publish()).await;
    assert!(matches!(claim, Claim::Refused), "{claim:?}");
}

#[sqlx::test(migrations = false)]
async fn a_decision_without_yes_only_shows_the_request(pool: PgPool) {
    let gateway = setup(&pool).await;
    let id = file(&gateway, &publish()).await.0.to_string();
    let digest = digest(&pool, &id).await;
    let before = rows(&pool).await;
    for verb in ["approve", "refuse"] {
        let output = refused(&pool, &[verb, &id, "--digest", &digest], "add --yes").await;
        assert!(output.out.contains("publishExport"), "{output:?}");
    }
    assert_eq!(rows(&pool).await, before);
}

/// Both verbs refuse with `why`, and nothing is written.
async fn neither(pool: &PgPool, id: &str, digest: &str, why: &str) {
    let before = rows(pool).await;
    for verb in ["approve", "refuse"] {
        refused(pool, &[verb, id, "--digest", digest, "--yes"], why).await;
    }
    assert_eq!(rows(pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn only_the_requests_own_whole_digest_decides_it(pool: PgPool) {
    let gateway = setup(&pool).await;
    let id = file(&gateway, &publish()).await.0.to_string();
    // A second request like the first shares its digest, so a prefix of it names both.
    let twin = file(&gateway, &publish()).await.0.to_string();
    let mut other = publish();
    other.resource = uid("Export", "q4");
    let other = file(&gateway, &other).await.0.to_string();
    let right = digest(&pool, &id).await;
    assert_eq!(digest(&pool, &twin).await, right);

    let whole = "give all 64 characters";
    for short in ["", &right[..8], &right[..16], &right[..63]] {
        neither(&pool, &id, short, whole).await;
    }
    neither(&pool, &id, &format!("{right}0"), whole).await;
    let wrong = "that is not the digest";
    neither(&pool, &id, &"0".repeat(64), wrong).await;
    neither(&pool, &id, &right.to_uppercase(), wrong).await;
    neither(&pool, &id, &digest(&pool, &other).await, wrong).await;
    neither(&pool, "999", &right, "there is no request 999").await;
    done(&pool, &["approve", &id, "--digest", &right, "--yes"]).await;
}

#[sqlx::test(migrations = false)]
async fn a_request_decided_or_expired_is_not_decided_again(pool: PgPool) {
    let gateway = setup(&pool).await;
    let approved = file(&gateway, &publish()).await;
    let rejected = file(&gateway, &publish()).await;
    let stale = file(&gateway, &publish()).await;
    let digest = digest(&pool, &approved.0.to_string()).await;
    answer(&pool, approved, true).await;
    answer(&pool, rejected, false).await;
    expire(&pool, stale).await;
    for (id, why) in [
        (approved, "is already approved"),
        (rejected, "is already refused"),
        (stale, "has expired"),
    ] {
        let id = id.0.to_string();
        neither(&pool, &id, &digest, why).await;
        refused(&pool, &["show", &id], why).await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_damaged_row_is_shown_and_not_decided(pool: PgPool) {
    let gateway = setup(&pool).await;
    let altered = planted(&gateway, r#"[[null,"record",0]]"#).await;
    let unreadable = planted(&gateway, "{}").await;

    let out = done(&pool, &["pending"]).await;
    assert!(
        out.contains(&format!("request {altered}  ALTERED\n")),
        "{out}"
    );
    assert!(out.contains("  ALTERED: these fields are not"), "{out}");
    assert!(
        out.contains("  digest    withheld: the fields are not"),
        "{out}"
    );
    assert!(!out.contains(&"0".repeat(64)), "{out}");
    let heading = format!("request {unreadable}  UNREADABLE\n");
    assert!(out.contains(&heading), "{out}");
    assert!(out.contains("  error     | "), "{out}");

    let zeros = "0".repeat(64);
    neither(&pool, &altered, &zeros, "has been altered").await;
    neither(&pool, &unreadable, &zeros, "cannot be read").await;
}

/// Changes a filed request as only the table's owner can.
async fn rewrite(owner: &PgPool, id: RequestId, change: &str) {
    let sql = format!(
        "update geekofio.approval_request set {change} where id = {}",
        id.0
    );
    let done = sqlx::raw_sql(AssertSqlSafe(sql)).execute(owner).await;
    assert_eq!(done.unwrap().rows_affected(), 1);
}

#[sqlx::test(migrations = false)]
async fn a_request_rewritten_after_it_was_shown_is_not_approved(pool: PgPool) {
    let gateway = setup(&pool).await;
    let first = file(&gateway, &publish()).await;
    let second = file(&gateway, &publish()).await;
    let mut other = publish();
    other.resource = uid("Export", "q4");
    let other = file(&gateway, &other).await;
    let shown = digest(&pool, &first.0.to_string()).await;

    rewrite(&pool, first, "resource = 'Geekofio::Export::\"q4\"'").await;
    neither(&pool, &first.0.to_string(), &shown, "has been altered").await;

    // With the digest rewritten to match, the row is another request's.
    let whole = format!(
        "(resource, digest) = (select r.resource, r.digest from geekofio.approval_request r
                                where r.id = {})",
        other.0
    );
    rewrite(&pool, second, &whole).await;
    let id = second.0.to_string();
    neither(&pool, &id, &shown, "that is not the digest").await;
}

#[sqlx::test(migrations = false)]
async fn a_request_a_stop_has_ended_is_neither_listed_nor_decided(pool: PgPool) {
    let gateway = setup(&pool).await;
    let waiting = file(&gateway, &publish()).await;
    let approved = file(&gateway, &publish()).await;
    let used = file(&gateway, &publish()).await;
    let rejected = file(&gateway, &publish()).await;
    let shown = digest(&pool, &waiting.0.to_string()).await;
    answer(&pool, approved, true).await;
    answer(&pool, used, true).await;
    answer(&pool, rejected, false).await;
    let outcome = claim(&pool, used, &publish()).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");

    stop::stop(&pool, None).await.unwrap();

    assert_eq!(done(&pool, &["pending"]).await, "0 waiting\n");
    for id in [waiting, approved] {
        let why = format!("a stop came after request {} was filed", id.0);
        neither(&pool, &id.0.to_string(), &shown, &why).await;
        refused(&pool, &["show", &id.0.to_string()], &why).await;
    }
    for (id, why) in [
        (used, "is already approved"),
        (rejected, "is already refused"),
    ] {
        neither(&pool, &id.0.to_string(), &shown, why).await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_request_filed_after_a_resume_is_not_taken_for_ended(pool: PgPool) {
    let gateway = setup(&pool).await;
    let stopped = stop::stop(&pool, None).await.unwrap().id;
    common::store::resume(&pool, stopped, "reviewed")
        .await
        .unwrap();
    let id = file(&gateway, &publish()).await;
    let shown = digest(&pool, &id.0.to_string()).await;
    answer(&pool, id, true).await;

    let id = id.0.to_string();
    neither(&pool, &id, &shown, "is already approved").await;
}

#[sqlx::test(migrations = false)]
async fn a_stop_that_lands_during_a_decision_is_named(pool: PgPool) {
    let gateway = setup(&pool).await;
    let id = file(&gateway, &publish()).await.0.to_string();
    let digest = digest(&pool, &id).await;
    plant(
        &pool,
        "approval_decision",
        "raise exception using errcode = 'check_violation',
                               constraint = 'approval_decision_before_stop';",
    )
    .await;

    let line = ["approve", &id, "--digest", &digest, "--yes"];
    let output = refused(&pool, &line, &format!("a stop came after request {id}")).await;

    assert!(!output.err.contains("meanwhile"), "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn a_decision_the_database_turns_down_says_so(pool: PgPool) {
    let gateway = setup(&pool).await;
    let id = file(&gateway, &publish()).await.0.to_string();
    let digest = digest(&pool, &id).await;
    let line = ["approve", &id, "--digest", &digest, "--yes"];
    plant(
        &pool,
        "approval_decision",
        "raise exception using errcode = 'check_violation';",
    )
    .await;
    refused(&pool, &line, "changed meanwhile: nothing was written").await;

    run(
        &pool,
        "create or replace function public.planted_approval_decision() returns trigger
           language plpgsql as $$ begin raise exception 'broken'; end $$",
    )
    .await;
    let output = untrusted(&pool, &line, "may or may not have happened").await;
    assert!(output.err.contains("broken"), "{output:?}");
    assert!(!output.out.contains("approved request"), "{output:?}");
}
