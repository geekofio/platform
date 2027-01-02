//! The forbidden attempts: who asked, what the policies would have allowed, and paging.

mod common;

use std::time::{Duration, Instant};

use common::store::DAY;
use common::store::audit::{case::Case, request};
use common::*;
use geekofio_audit::Entry;
use geekofio_gateway::cedar_policy::Context;
use geekofio_gateway::{Decision, DenyReason};
use geekofio_steward::{DONE, REFUSED, Setup, UNTRUSTED, USAGE};
use geekofio_store::audit;
use serde_json::json;
use sqlx::{AssertSqlSafe, PgPool};

const SUMMARY_ALLOWED: &str = "!! THE POLICIES WOULD HAVE ALLOWED";

async fn attempt(pool: &PgPool, agent: &str, reason: DenyReason) -> Entry {
    let case = Case::new(&["root", agent]);
    audit::append(pool, &request(&case), &Decision::Deny(reason))
        .await
        .unwrap()
}

async fn forbidden(pool: &PgPool, agent: &str) -> Entry {
    let reason = DenyReason::ForbiddenAction {
        agent: None,
        refusal: Box::new(DenyReason::EmptyChain),
    };
    attempt(pool, agent, reason).await
}

async fn permitted(pool: &PgPool, agent: &str) -> Entry {
    let reason = DenyReason::ForbiddenPermitted {
        agent: None,
        needs_approval: false,
    };
    attempt(pool, agent, reason).await
}

/// A forbidden row holding whatever strings it is given, as only raw SQL writes one.
async fn planted(pool: &PgPool, sequence: i64, chain: &[&str], action: &str, resource: &str) {
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("alter table geekofio.audit_entry disable trigger audit_entry_follows")
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::query(
        "insert into geekofio.audit_entry
         values ($1, (extract(epoch from clock_timestamp()) * 1000000::numeric)::int8,
                 $2, $3, $4, '[[null,\"record\",0]]', 'deny', 'forbidden_action', ''::bytea,
                 decode(repeat('00', 32), 'hex'), decode(repeat('00', 32), 'hex'))",
    )
    .bind(sequence)
    .bind(chain)
    .bind(action)
    .bind(resource)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query("alter table geekofio.audit_entry enable always trigger audit_entry_follows")
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();
}

/// `count` forbidden rows, stamped at the start of 1970.
async fn flood(pool: &PgPool, count: u32) {
    let sql = format!(
        "alter table geekofio.audit_entry disable trigger audit_entry_follows;
         insert into geekofio.audit_entry
         select g, g, array['flood'], 'action', 'resource', '[[null,\"record\",0]]', 'deny',
                'forbidden_action', ''::bytea, decode(repeat('00', 32), 'hex'),
                decode(repeat('00', 32), 'hex')
           from generate_series(0, {count} - 1) g;
         alter table geekofio.audit_entry enable always trigger audit_entry_follows"
    );
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// The sequence numbers of the attempts listed, leaving out the one the summary repeats.
fn listed(out: &str) -> Vec<u64> {
    let (_, list) = out
        .split_once("attempts, newest first\n")
        .or_else(|| out.split_once("attempts after "))
        .unwrap_or_else(|| panic!("no list in {out}"));
    list.lines()
        .filter_map(|line| line.strip_prefix("attempt "))
        .map(|rest| rest.split(' ').next().unwrap().parse().unwrap())
        .collect()
}

/// Runs the command the output offers on the line starting with `label`.
async fn follow(pool: &PgPool, out: &str, label: &str) -> String {
    let line: Vec<&str> = value(out, label).split(' ').collect();
    done(pool, &line).await
}

#[sqlx::test(migrations = false)]
async fn an_empty_log_has_nothing_to_list(pool: PgPool) {
    migrate(&pool).await;

    let out = done(&pool, &["flagged"]).await;

    assert_eq!(
        out,
        "since 1970-01-01 00:00:00 UTC\n  that is, the start: there is no check-in\n\
         the policies would have allowed: 0\nagents that asked: 0\n\
         attempts, newest first\nno attempts to list\nno older attempts in this window\n"
    );
}

#[sqlx::test(migrations = false)]
async fn what_the_policies_allowed_comes_first_then_who_asked_then_the_list(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    let serious = permitted(&pool, "peer").await;
    forbidden(&pool, "worker").await;
    let last = forbidden(&pool, "worker").await;

    let out = done(&pool, &["flagged"]).await;

    assert!(out.contains("  that is, the last check-in\n"), "{out}");
    let allowed = out.find(&format!("{SUMMARY_ALLOWED} 1\n")).unwrap();
    let asked = out.find("agents that asked: 2\n").unwrap();
    let list = out.find("attempts, newest first\n").unwrap();
    assert!(allowed < asked && asked < list, "{out}");
    let worker = format!(
        "  attempts: 2, newest: {}\n  agent     | Agent::\"worker\"\n",
        last.sequence
    );
    assert!(out[asked..list].contains(&worker), "{out}");
    assert_eq!(listed(&out), [2, 1, 0]);
    let marked = format!("attempt {}  !! POLICIES ALLOWED IT !!\n", serious.sequence);
    assert_eq!(out[..asked].matches(&marked).count(), 1, "{out}");
    assert_eq!(out[list..].matches(&marked).count(), 1, "{out}");
    assert_eq!(out.matches("POLICIES ALLOWED IT").count(), 2, "{out}");
    let newest = &out[list..];
    for field in [
        "  time      2",
        "  agent     | Agent::\"worker\"\n",
        "  action    | Action::\"push\"\n",
        "  resource  | Repo::\"octo-org/example\"\n",
        "  reason    forbidden_action\n",
        "  reason    forbidden_permitted\n",
    ] {
        assert!(newest.contains(field), "{field:?} not in {out}");
    }
    assert!(
        out.ends_with("what comes later: flagged --after 2\n"),
        "{out}"
    );
}

#[sqlx::test(migrations = false)]
async fn the_window_opens_at_the_last_check_in_and_a_stop_does_not_move_it(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    forbidden(&pool, "old").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    check_in(&pool, DAY).await;
    let new = forbidden(&pool, "new").await;
    done(&pool, &["stop", "--yes"]).await;

    let out = done(&pool, &["flagged"]).await;
    assert_eq!(listed(&out), [new.sequence], "{out}");
    assert!(out.contains("agents that asked: 1\n"), "{out}");
    let status = done(&pool, &["status"]).await;
    let line = "forbidden since check-in: 1, run `flagged`\n";
    assert!(status.contains(line), "{status}");

    let out = done(&pool, &["flagged", "--since", "2000-01-01T00:00:00Z"]).await;
    assert_eq!(listed(&out), [new.sequence, 0], "{out}");
    assert!(out.contains("  that is, as --since asks\n"), "{out}");
    assert!(out.contains("agents that asked: 2\n"), "{out}");
    let out = done(&pool, &["flagged", "--since", "2099-01-01T00:00:00Z"]).await;
    assert!(out.contains("no attempts to list\n"), "{out}");
    assert!(out.contains("agents that asked: 0\n"), "{out}");

    let stopped = geekofio_store::stop::latest(&pool).await.unwrap().unwrap();
    geekofio_store::stop::resume(&pool, stopped.id, stopped.recorded, "reviewed")
        .await
        .unwrap();
    check_in(&pool, DAY).await;
    let status = done(&pool, &["status"]).await;
    let line = "forbidden since check-in: 0\n";
    assert!(status.contains(line), "{status}");
}

#[sqlx::test(migrations = false)]
async fn a_flood_leaves_the_one_attempt_named_and_reachable(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    forbidden(&pool, "quiet").await;
    for _ in 0..60 {
        forbidden(&pool, "loud").await;
    }

    let out = done(&pool, &["flagged"]).await;

    let (summary, _) = out.split_once("attempts, newest first").unwrap();
    let quiet = "  attempts: 1, newest: 0\n  agent     | Agent::\"quiet\"\n";
    assert!(summary.contains(quiet), "{out}");
    assert!(summary.contains("  attempts: 60, newest: 60\n"), "{out}");
    assert_eq!(listed(&out), (11..61).rev().collect::<Vec<_>>());
    assert!(out.contains("older attempts not shown: 11\n"), "{out}");

    let status = done(&pool, &["status"]).await;
    let line = "forbidden since check-in: 61, run `flagged`\n";
    assert!(status.contains(line), "{status}");

    // The next page keeps the window it was offered from.
    tokio::time::sleep(Duration::from_millis(5)).await;
    check_in(&pool, DAY).await;
    let older = follow(&pool, &out, "next: ").await;
    assert_eq!(listed(&older), (0..11).rev().collect::<Vec<_>>(), "{older}");
    assert!(older.contains("no older attempts"), "{older}");
    assert!(!older.contains("agents that asked"), "{older}");
    assert!(!older.contains("what comes later"), "{older}");

    let later = follow(&pool, &out, "what comes later: ").await;
    assert_eq!(listed(&later), [0u64; 0], "{later}");
    assert!(
        later.contains("what comes later: flagged --after 60\n"),
        "{later}"
    );
    forbidden(&pool, "loud").await;
    let later = follow(&pool, &out, "what comes later: ").await;
    assert_eq!(listed(&later), [61], "{later}");

    let forward = done(&pool, &["flagged", "--after", "0"]).await;
    assert_eq!(listed(&forward), (1..51).collect::<Vec<_>>(), "{forward}");
    assert!(
        forward.contains("newer attempts not shown: 11\n"),
        "{forward}"
    );
    let rest = follow(&pool, &forward, "next: ").await;
    assert_eq!(listed(&rest), (51..62).collect::<Vec<_>>(), "{rest}");
}

#[sqlx::test(migrations = false)]
async fn a_count_that_stopped_does_not_read_as_exact(pool: PgPool) {
    migrate(&pool).await;
    flood(&pool, 1051).await;
    let floor = "more than 1000, not counted further";

    let out = done(&pool, &["flagged"]).await;
    let line = format!("older attempts not shown: {floor}\n");
    assert!(out.contains(&line), "{out}");
    let out = done(&pool, &["flagged", "--after", "0"]).await;
    assert!(out.contains("newer attempts not shown: 1000\n"), "{out}");
    // These rows carry no real hashes, so the log itself does not verify.
    let status = tool(&pool, &["status"]).await.out;
    let line = "forbidden since check-in: more than 1050 (no check-in yet), run `flagged`\n";
    assert!(status.contains(line), "{status}");
}

#[sqlx::test(migrations = false)]
async fn a_time_or_a_page_that_is_not_one_is_refused(pool: PgPool) {
    migrate(&pool).await;
    for line in [
        &["flagged", "--since", "yesterday"][..],
        &["flagged", "--since", "2027-01-01"],
        &["flagged", "--since", "1969-12-31T23:59:59Z"],
        &["flagged", "--before", "-1"],
        &["flagged", "--before", "1", "--after", "1"],
        &["flagged", "--since", "2027-01-01T00:00:00Z", "--after", "1"],
    ] {
        let output = tool(&pool, line).await;
        assert_eq!(output.code, USAGE, "{line:?}: {output:?}");
    }
}

#[sqlx::test(migrations = false)]
async fn hostile_strings_are_escaped_and_cut(pool: PgPool) {
    const HOSTILE: &str = "a\u{1b}[2J\u{9b}\r\u{202e}\u{2067}\nattempt 99\n!! é";
    const ESCAPED: &str = r"a\u{1b}[2J\u{9b}\u{d}\u{202e}\u{2067}\u{a}attempt 99\u{a}!! \u{e9}";
    migrate(&pool).await;
    planted(&pool, 0, &[HOSTILE], HOSTILE, HOSTILE).await;
    let long = format!("{}END", "x".repeat(2000));
    planted(&pool, 1, &[&long], &long, &long).await;

    for line in [&["flagged"][..], &["flagged", "--after", "0"]] {
        let out = done(&pool, line).await;
        assert!(
            out.bytes()
                .all(|b| b == b'\n' || (b' '..=b'~').contains(&b)),
            "{out:?}"
        );
        for row in out.lines() {
            assert!(row.len() <= 80, "{row}");
            assert!(!row.starts_with("attempt 99"), "{out}");
        }
        assert!(out.contains("[cut: 1491 more characters]"), "{out}");
        assert!(!out.contains("END"), "{out}");
    }
    let out = done(&pool, &["flagged"]).await;
    let (summary, list) = out.split_once("attempts, newest first").unwrap();
    let joined: String = list
        .split_once("attempt 0\n")
        .unwrap()
        .1
        .lines()
        .filter_map(|row| row.split_once("| ").map(|(_, value)| value))
        .collect();
    assert_eq!(joined, ESCAPED.repeat(3), "{out}");
    assert!(summary.contains(r"a\u{1b}[2J"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn an_attempt_with_no_asker_is_not_taken_for_an_agents(pool: PgPool) {
    migrate(&pool).await;
    planted(&pool, 0, &[], "a", "r").await;
    planted(&pool, 1, &["not recorded"], "a", "r").await;

    let out = done(&pool, &["flagged"]).await;

    // Once in the summary and once in the list, each.
    assert_eq!(
        out.matches("  agent     not recorded\n").count(),
        2,
        "{out}"
    );
    assert_eq!(
        out.matches("  agent     | not recorded\n").count(),
        2,
        "{out}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_summary_that_times_out_leaves_the_list_on_the_screen(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    permitted(&pool, "peer").await;
    run(
        &pool,
        "alter table geekofio.audit_entry enable row level security;
         create policy stall on geekofio.audit_entry for select to geekofio_steward using (
             case when current_query() like '%with asked as%'
                  then pg_sleep(8) is null else true end)",
    )
    .await;
    let setup = Setup {
        statement_timeout: Duration::from_secs(2),
        ..Setup::default()
    };

    let output = tool_setup(setup, &pool, &["flagged"]).await;

    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(output.err.contains("statement timeout"), "{output:?}");
    let out = &output.out;
    assert!(
        out.contains("summary unavailable, see the error\n"),
        "{out}"
    );
    assert!(!out.contains("agents that asked"), "{out}");
    assert!(!out.contains("would have allowed: 0"), "{out}");
    assert_eq!(listed(out), [0], "{out}");
    assert!(out.contains("!! POLICIES ALLOWED IT !!"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn a_check_in_that_cannot_be_read_widens_the_window_and_says_so(pool: PgPool) {
    migrate(&pool).await;
    forbidden(&pool, "old").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    check_in(&pool, DAY).await;
    run(
        &pool,
        "revoke select on geekofio.steward_check_in from geekofio_steward",
    )
    .await;

    let output = untrusted(&pool, &["flagged"], "permission denied").await;
    let why = "the start: the check-in cannot be read";
    assert!(output.out.contains(why), "{output:?}");
    assert_eq!(listed(&output.out), [0], "{output:?}");

    let output = tool(&pool, &["status"]).await;
    let line = "forbidden since check-in: unavailable, see the error\n";
    assert!(output.out.contains(line), "{output:?}");
    assert!(
        output.out.contains("spending this month: no cap"),
        "{output:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_narrow_terminal_gets_shorter_lines_or_nothing(pool: PgPool) {
    migrate(&pool).await;
    planted(&pool, 0, &[&"x".repeat(100)], "a", "r").await;
    let wide = |columns| Setup {
        columns: Some(columns),
        ..Setup::default()
    };

    for line in [
        &["flagged"][..],
        &["flagged", "--after", "0"],
        &["flagged", "--before", "1"],
    ] {
        let output = tool_setup(wide(39), &pool, line).await;
        assert_eq!(
            (output.code, output.out.as_str()),
            (REFUSED, ""),
            "{line:?}"
        );
    }

    let output = tool_setup(wide(40), &pool, &["flagged"]).await;
    assert_eq!(output.code, DONE, "{output:?}");
    let values = output.out.lines().filter(|row| row.contains("| "));
    assert_eq!(values.map(str::len).max(), Some(40), "{}", output.out);
}

#[sqlx::test(migrations = false)]
async fn agents_past_those_named_are_counted(pool: PgPool) {
    migrate(&pool).await;
    for agent in 0..52 {
        forbidden(&pool, &format!("n{agent}")).await;
    }

    let out = done(&pool, &["flagged"]).await;

    assert!(out.contains("agents that asked: 52\n"), "{out}");
    assert!(out.contains("agents not named here: 2\n"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn an_agent_the_policies_would_have_allowed_is_marked_under_a_flood(pool: PgPool) {
    migrate(&pool).await;
    permitted(&pool, "a").await;
    forbidden(&pool, "a").await;
    for _ in 0..60 {
        forbidden(&pool, "b").await;
    }

    let out = done(&pool, &["flagged"]).await;

    let (summary, _) = out.split_once("attempts, newest first").unwrap();
    let marked = "  attempts: 2, newest: 1  !! POLICIES ALLOWED 1 !!\n  agent     | Agent::\"a\"\n";
    assert!(summary.contains(marked), "{out}");
    let unmarked = "  attempts: 60, newest: 61\n  agent     | Agent::\"b\"\n";
    assert!(summary.contains(unmarked), "{out}");
}

#[sqlx::test(migrations = false)]
async fn a_summary_that_never_arrives_does_not_hold_back_the_list(pool: PgPool) {
    migrate(&pool).await;
    forbidden(&pool, "peer").await;
    // The server is left to run the statement, as where its answer is lost on the way.
    run(
        &pool,
        "alter table geekofio.audit_entry enable row level security;
         create policy stall on geekofio.audit_entry for select to geekofio_steward using (
             case when current_query() like '%with asked as%'
                  then pg_sleep(8) is null else true end)",
    )
    .await;
    let setup = Setup {
        summary_timeout: Duration::from_secs(2),
        ..Setup::default()
    };
    let began = Instant::now();

    let output = tool_setup(setup, &pool, &["flagged"]).await;

    assert!(began.elapsed() < Duration::from_secs(7), "{output:?}");
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(output.err.contains("did not arrive in time"), "{output:?}");
    let out = &output.out;
    assert!(
        out.contains("summary unavailable, see the error\n"),
        "{out}"
    );
    assert_eq!(listed(out), [0], "{out}");
}

#[sqlx::test(migrations = false)]
async fn a_list_that_fails_too_does_not_lose_the_summarys_failure(pool: PgPool) {
    migrate(&pool).await;
    forbidden(&pool, "peer").await;
    run(
        &pool,
        "alter table geekofio.audit_entry enable row level security;
         create policy stall on geekofio.audit_entry for select to geekofio_steward using (
             pg_sleep(8) is null)",
    )
    .await;
    let setup = Setup {
        summary_timeout: Duration::from_secs(1),
        statement_timeout: Duration::from_secs(3),
        ..Setup::default()
    };

    let output = tool_setup(setup, &pool, &["flagged"]).await;

    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    let summary = output.err.find("did not arrive in time");
    let list = output.err.find("statement timeout");
    assert!(summary.is_some() && summary < list, "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn the_idle_limit_does_not_cut_a_summary_that_is_still_running(pool: PgPool) {
    migrate(&pool).await;
    forbidden(&pool, "peer").await;
    run(
        &pool,
        "alter table geekofio.audit_entry enable row level security;
         create policy slow on geekofio.audit_entry for select to geekofio_steward using (
             case when current_query() like '%with asked as%'
                  then pg_sleep(2)::text is not null else true end)",
    )
    .await;
    let setup = Setup {
        idle_timeout: Duration::from_secs(1),
        ..Setup::default()
    };

    let output = tool_setup(setup, &pool, &["flagged"]).await;

    assert_eq!((output.code, output.err.as_str()), (DONE, ""), "{output:?}");
    assert!(output.out.contains("agents that asked: 1\n"), "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn an_attempt_logged_under_another_name_shows_the_one_the_agent_gave(pool: PgPool) {
    migrate(&pool).await;
    forbidden(&pool, "worker").await;
    let plain = done(&pool, &["flagged"]).await;
    assert!(!plain.contains("  named "), "{plain}");

    let mut case = Case::new(&["root", "worker"]);
    let named = json!({ "namedAction": "replyAboutWork" });
    case.context = Context::from_json_value(named, None).unwrap();
    let reason = DenyReason::ForbiddenAction {
        agent: None,
        refusal: Box::new(DenyReason::EmptyChain),
    };
    audit::append(&pool, &request(&case), &Decision::Deny(reason))
        .await
        .unwrap();

    let out = done(&pool, &["flagged"]).await;

    let line = "  named     | replyAboutWork\n";
    assert_eq!(out.matches(line).count(), 1, "{out}");
}
