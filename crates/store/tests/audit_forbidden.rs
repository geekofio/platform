//! The steward's lists of forbidden attempts.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::audit::{AS_GATEWAY, AS_STEWARD, append, case::Case, database_code, request};
use common::{migrate, run, session};
use geekofio_audit::{Entry, ReasonCode};
use geekofio_gateway::cedar_policy::Context;
use geekofio_gateway::{Decision, DenyReason, MAX_CONTEXT_DEPTH};
use geekofio_store::StoreError;
use geekofio_store::audit::{
    self, Attempt, MAX_COUNTED, MAX_FORBIDDEN, More, forbidden_after, forbidden_by_agent,
    forbidden_since,
};
use serde_json::json;
use sqlx::{AssertSqlSafe, PgPool};

const MICRO: Duration = Duration::from_micros(1);

async fn attempt(pool: &PgPool, chain: &[&str], reason: DenyReason) -> Entry {
    let case = Case::new(chain);
    audit::append(pool, &request(&case), &Decision::Deny(reason))
        .await
        .unwrap()
}

fn action_refused() -> DenyReason {
    DenyReason::ForbiddenAction {
        agent: None,
        refusal: Box::new(DenyReason::EmptyChain),
    }
}

fn not_refused() -> DenyReason {
    DenyReason::ForbiddenPermitted {
        agent: None,
        needs_approval: false,
    }
}

async fn forbidden(pool: &PgPool, agent: &str) -> Entry {
    attempt(pool, &["a", agent], action_refused()).await
}

fn time(entry: &Entry) -> SystemTime {
    UNIX_EPOCH + Duration::from_micros(entry.time_micros)
}

fn micros(micros: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_micros(micros)
}

/// Rows `from..to`, each stamped with its sequence in microseconds, written past the chain's
/// check because nothing here reads hashes.
async fn seed(pool: &PgPool, from: u64, to: u64, reason: Option<&str>) {
    let outcome = if reason.is_some() { "deny" } else { "allow" };
    let reason = reason.map_or("null".to_owned(), |code| format!("'{code}'"));
    let detail = if outcome == "deny" { "''" } else { "null" };
    let sql = format!(
        "alter table geekofio.audit_entry disable trigger audit_entry_follows;
         insert into geekofio.audit_entry
         select g, g, array['root', 'agent'], 'action', 'resource', '[[null,\"record\",0]]',
                '{outcome}', {reason}, {detail}::bytea, decode(repeat('00', 32), 'hex'),
                decode(repeat('00', 32), 'hex')
           from generate_series({from}, {to} - 1) g;
         alter table geekofio.audit_entry enable always trigger audit_entry_follows"
    );
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

fn of(attempts: &[Attempt]) -> Vec<u64> {
    attempts.iter().map(|one| one.sequence).collect()
}

async fn since(pool: &PgPool, time: SystemTime) -> (Vec<u64>, More) {
    let found = forbidden_since(pool, time, None).await.unwrap();
    (of(&found.attempts), found.more)
}

async fn after(pool: &PgPool, sequence: Option<u64>) -> (Vec<u64>, More) {
    let found = forbidden_after(pool, sequence).await.unwrap();
    (of(&found.attempts), found.more)
}

fn down(from: u64, to: u64) -> Vec<u64> {
    (from..to).rev().collect()
}

#[sqlx::test(migrations = false)]
async fn it_lists_the_two_forbidden_codes_newest_first(pool: PgPool) {
    migrate(&pool).await;
    let first = forbidden(&pool, "b").await;
    append(&pool).await;
    attempt(&pool, &["a"], DenyReason::LeaseLapsed).await;
    let last = attempt(&pool, &["a"], not_refused()).await;

    let found = forbidden_since(&pool, UNIX_EPOCH, None).await.unwrap();

    let listed = |entry: &Entry, reason| Attempt {
        sequence: entry.sequence,
        time: time(entry),
        agent: entry.chain.last().cloned(),
        action: entry.action.clone(),
        named_action: None,
        resource: entry.resource.clone(),
        reason,
    };
    assert_eq!(
        found.attempts,
        [
            listed(&last, ReasonCode::ForbiddenPermitted),
            listed(&first, ReasonCode::ForbiddenAction),
        ]
    );
    assert_eq!(found.more, More::Exactly(0));
    assert!(
        found.attempts[1]
            .agent
            .as_deref()
            .unwrap()
            .contains("\"b\"")
    );
}

#[sqlx::test(migrations = false)]
async fn since_takes_the_boundary_and_no_earlier(pool: PgPool) {
    migrate(&pool).await;
    let older = forbidden(&pool, "b").await;
    tokio::time::sleep(Duration::from_millis(2)).await;
    let newer = forbidden(&pool, "b").await;
    let both = vec![newer.sequence, older.sequence];
    let one = (both[..1].to_vec(), More::Exactly(0));
    let two = (both, More::Exactly(0));

    assert_eq!(since(&pool, time(&older) - MICRO).await, two);
    assert_eq!(since(&pool, time(&older)).await, two);
    assert_eq!(since(&pool, time(&older) + MICRO).await, one);
    assert_eq!(since(&pool, time(&newer)).await, one);
    let none = (Vec::new(), More::Exactly(0));
    assert_eq!(since(&pool, time(&newer) + MICRO).await, none);
    assert_eq!(since(&pool, UNIX_EPOCH - MICRO).await, two);
    let far = UNIX_EPOCH + Duration::from_secs(1 << 60);
    let refused = forbidden_since(&pool, far, None).await;
    assert!(matches!(refused, Err(StoreError::Time)), "{refused:?}");
}

#[sqlx::test(migrations = false)]
async fn a_page_counts_only_what_its_window_holds(pool: PgPool) {
    migrate(&pool).await;
    assert_eq!(MAX_FORBIDDEN, 50);
    seed(&pool, 0, 70, Some("forbidden_action")).await;

    let all = since(&pool, UNIX_EPOCH).await;
    assert_eq!(all, (down(20, 70), More::Exactly(20)));
    let windowed = since(&pool, micros(10)).await;
    assert_eq!(windowed, (down(20, 70), More::Exactly(10)));
    let exact = since(&pool, micros(20)).await;
    assert_eq!(exact, (down(20, 70), More::Exactly(0)));
    let newest = since(&pool, micros(69)).await;
    assert_eq!(newest, (vec![69], More::Exactly(0)));
}

#[sqlx::test(migrations = false)]
async fn paging_reaches_every_attempt_in_both_directions(pool: PgPool) {
    migrate(&pool).await;
    seed(&pool, 0, 120, Some("forbidden_action")).await;

    let older = forbidden_since(&pool, micros(5), Some(70)).await.unwrap();
    assert_eq!(
        (of(&older.attempts), older.more),
        (down(20, 70), More::Exactly(15))
    );
    let oldest = forbidden_since(&pool, micros(5), Some(20)).await.unwrap();
    assert_eq!(
        (of(&oldest.attempts), oldest.more),
        (down(5, 20), More::Exactly(0))
    );
    let past = forbidden_since(&pool, UNIX_EPOCH, Some(u64::MAX))
        .await
        .unwrap();
    assert_eq!(of(&past.attempts), down(70, 120));

    let up = |from: u64, to: u64| (from..to).collect::<Vec<_>>();
    assert_eq!(after(&pool, None).await, (up(0, 50), More::Exactly(70)));
    assert_eq!(
        after(&pool, Some(49)).await,
        (up(50, 100), More::Exactly(20))
    );
    assert_eq!(
        after(&pool, Some(99)).await,
        (up(100, 120), More::Exactly(0))
    );
    assert_eq!(
        after(&pool, Some(119)).await,
        (Vec::new(), More::Exactly(0))
    );
    assert_eq!(
        after(&pool, Some(u64::MAX)).await,
        (Vec::new(), More::Exactly(0))
    );
}

#[sqlx::test(migrations = false)]
async fn counting_stops_at_a_fixed_number(pool: PgPool) {
    migrate(&pool).await;
    assert_eq!(MAX_COUNTED, 1000);
    seed(&pool, 0, 1050, Some("forbidden_action")).await;
    assert_eq!(since(&pool, UNIX_EPOCH).await.1, More::Exactly(1000));
    assert_eq!(after(&pool, None).await.1, More::Exactly(1000));

    seed(&pool, 1050, 1051, Some("forbidden_action")).await;
    assert_eq!(since(&pool, UNIX_EPOCH).await.1, More::AtLeast(1000));
    assert_eq!(after(&pool, None).await.1, More::AtLeast(1000));
}

#[sqlx::test(migrations = false)]
async fn a_flood_hides_no_other_agent(pool: PgPool) {
    migrate(&pool).await;
    let lead = forbidden(&pool, "lead").await;
    let serious = attempt(&pool, &["a", "peer"], not_refused()).await;
    for _ in 0..MAX_FORBIDDEN + 1 {
        forbidden(&pool, "worker").await;
    }

    let first = forbidden_since(&pool, UNIX_EPOCH, None).await.unwrap();
    assert_eq!(first.more, More::Exactly(3));
    let last = first.attempts.last().unwrap().sequence;
    let rest = forbidden_since(&pool, UNIX_EPOCH, Some(last))
        .await
        .unwrap();
    assert!(of(&rest.attempts).contains(&lead.sequence));

    let summary = forbidden_by_agent(&pool, UNIX_EPOCH).await.unwrap();
    let asked: Vec<_> = summary
        .agents
        .iter()
        .map(|asker| (asker.newest.agent.clone(), asker.attempts))
        .collect();
    let name = |entry: &Entry| entry.chain.last().cloned();
    let worker = first.attempts[0].agent.clone();
    assert_eq!(asked, [(worker, 51), (name(&serious), 1), (name(&lead), 1)]);
    let allowed: Vec<_> = summary.agents.iter().map(|asker| asker.permitted).collect();
    assert_eq!(allowed, [0, 1, 0]);
    assert_eq!(summary.agents[0].newest, first.attempts[0]);
    assert_eq!(summary.more_agents, 0);
    assert_eq!(summary.permitted, 1);
    let newest = summary.newest_permitted.unwrap();
    assert_eq!(newest.sequence, serious.sequence);
    assert_eq!(newest.reason, ReasonCode::ForbiddenPermitted);
}

#[sqlx::test(migrations = false)]
async fn a_summary_counts_the_windows_unrefused_and_gives_the_newest(pool: PgPool) {
    migrate(&pool).await;
    attempt(&pool, &["a"], not_refused()).await;
    tokio::time::sleep(Duration::from_millis(2)).await;
    let first = attempt(&pool, &["b"], not_refused()).await;
    let second = attempt(&pool, &["c"], not_refused()).await;
    forbidden(&pool, "d").await;

    let summary = forbidden_by_agent(&pool, time(&first)).await.unwrap();

    assert_eq!(summary.permitted, 2);
    let newest = summary.newest_permitted.unwrap();
    assert_eq!(newest.sequence, second.sequence);
}

#[sqlx::test(migrations = false)]
async fn a_summary_names_a_bounded_number_of_agents_in_its_window(pool: PgPool) {
    migrate(&pool).await;
    let old = attempt(&pool, &["old"], not_refused()).await;
    tokio::time::sleep(Duration::from_millis(2)).await;
    let mut entries = Vec::new();
    for agent in 0..MAX_FORBIDDEN + 2 {
        entries.push(forbidden(&pool, &format!("n{agent}")).await);
    }
    // A uid that could not be logged leaves the chain empty.
    let nameless = attempt(&pool, &[], action_refused()).await;

    let summary = forbidden_by_agent(&pool, time(&entries[0])).await.unwrap();

    assert_eq!(summary.agents.len(), MAX_FORBIDDEN);
    assert_eq!(summary.more_agents, 3);
    assert_eq!(summary.agents[0].newest.sequence, nameless.sequence);
    assert_eq!(summary.agents[0].newest.agent, None);
    assert_eq!(summary.permitted, 0);
    assert_eq!(summary.newest_permitted, None);
    let all = forbidden_by_agent(&pool, time(&old)).await.unwrap();
    assert_eq!((all.more_agents, all.permitted), (4, 1));
}

#[sqlx::test(migrations = false)]
async fn the_lists_read_the_partial_indexes(pool: PgPool) {
    migrate(&pool).await;
    seed(&pool, 0, 20_000, None).await;
    seed(&pool, 20_000, 20_100, Some("forbidden_action")).await;
    run(&pool, "analyze geekofio.audit_entry").await;
    let reader = session(&pool, AS_STEWARD).await;
    let scans = |index: &'static str| {
        let pool = pool.clone();
        let reader = reader.clone();
        async move {
            run(&reader, "select pg_stat_force_next_flush()").await;
            sqlx::query_scalar::<_, i64>(
                "select idx_scan from pg_stat_user_indexes where indexrelname = $1",
            )
            .bind(index)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (by_time, by_sequence) = (
        "audit_entry_forbidden_time",
        "audit_entry_forbidden_sequence",
    );
    assert_eq!((scans(by_time).await, scans(by_sequence).await), (0, 0));

    since(&reader, UNIX_EPOCH).await;
    assert!(scans(by_time).await > 0, "the window's start");
    let paged = scans(by_sequence).await;
    assert!(paged > 0, "the window's page");
    after(&reader, None).await;
    assert!(scans(by_sequence).await > paged, "the forward page");
}

// Rows handed back by any scan of the log.
const ROWS_READ: &str = "
    select (coalesce((select sum(idx_tup_read) from pg_stat_user_indexes
                       where relname = 'audit_entry'), 0)
            + (select seq_tup_read from pg_stat_user_tables
                where relname = 'audit_entry'))::bigint
";

#[sqlx::test(migrations = false)]
async fn a_page_reads_no_more_than_it_counts(pool: PgPool) {
    migrate(&pool).await;
    seed(&pool, 0, 20_000, None).await;
    seed(&pool, 20_000, 25_000, Some("forbidden_action")).await;
    run(&pool, "analyze geekofio.audit_entry").await;
    let reader = session(&pool, AS_STEWARD).await;
    let read = || async {
        run(&reader, "select pg_stat_force_next_flush()").await;
        sqlx::query_scalar::<_, i64>(ROWS_READ)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    // The page, the rows counted past it and the one that opens the window, twice over.
    let most = 2 * (50 + 1000 + 1) + 10;

    let start = read().await;
    since(&reader, UNIX_EPOCH).await;
    let windowed = read().await;
    assert!(windowed - start <= most, "{}", windowed - start);
    after(&reader, None).await;
    let forward = read().await - windowed;
    assert!(forward > 0 && forward <= most, "{forward}");
}

#[sqlx::test(migrations = false)]
async fn only_a_role_that_reads_the_log_gets_the_lists(pool: PgPool) {
    migrate(&pool).await;
    forbidden(&pool, "b").await;
    for role in [AS_STEWARD, AS_GATEWAY, "set role geekofio_auditor"] {
        let reader = session(&pool, role).await;
        assert_eq!(since(&reader, UNIX_EPOCH).await.0, [0], "{role}");
        assert_eq!(after(&reader, None).await.0, [0], "{role}");
        let summary = forbidden_by_agent(&reader, UNIX_EPOCH).await.unwrap();
        assert_eq!(summary.agents.len(), 1, "{role}");
    }
    let stranger = session(&pool, "set role pg_monitor").await;
    let refused = forbidden_since(&stranger, UNIX_EPOCH, None).await;
    assert_eq!(database_code(&refused), "42501");
    let refused = forbidden_after(&stranger, None).await;
    assert_eq!(database_code(&refused), "42501");
    let refused = forbidden_by_agent(&stranger, UNIX_EPOCH).await;
    assert_eq!(database_code(&refused), "42501");
}

#[sqlx::test(migrations = false)]
async fn an_attempt_carries_the_action_its_agent_named(pool: PgPool) {
    migrate(&pool).await;
    let named = json!({ "namedAction": "messageBusiness" });
    // A value that is no name gives none.
    for context in [named, json!({}), json!({ "namedAction": 1 })] {
        let mut case = Case::new(&["a"]);
        case.context = Context::from_json_value(context, None).unwrap();
        let decision = Decision::Deny(action_refused());
        audit::append(&pool, &request(&case), &decision)
            .await
            .unwrap();
    }
    let expected = [None, None, Some("messageBusiness".to_owned())];

    let newest = forbidden_since(&pool, UNIX_EPOCH, None).await.unwrap();
    let oldest = forbidden_after(&pool, None).await.unwrap();

    let named = |attempts: &[Attempt]| -> Vec<_> {
        let named = attempts.iter().map(|one| one.named_action.clone());
        named.collect()
    };
    assert_eq!(named(&newest.attempts), expected);
    let mut reversed = named(&oldest.attempts);
    reversed.reverse();
    assert_eq!(reversed, expected);
}

#[sqlx::test(migrations = false)]
async fn an_attempt_whose_context_cannot_be_decoded_is_listed_with_no_named_action(pool: PgPool) {
    migrate(&pool).await;
    seed(&pool, 0, 1, Some("forbidden_action")).await;
    // A record that says it has two members and holds one, which only raw SQL writes.
    run(
        &pool,
        r#"alter table geekofio.audit_entry disable trigger user;
           update geekofio.audit_entry set context =
               '[[null,"record",2],["namedAction","string","messageBusiness"]]';
           alter table geekofio.audit_entry enable trigger user"#,
    )
    .await;

    let found = forbidden_since(&pool, UNIX_EPOCH, None).await.unwrap();

    assert_eq!(of(&found.attempts), [0]);
    assert_eq!(found.attempts[0].named_action, None);
}

#[sqlx::test(migrations = false)]
async fn the_named_action_is_read_from_the_deepest_context_the_log_keeps(pool: PgPool) {
    migrate(&pool).await;
    let deep = (0..MAX_CONTEXT_DEPTH).fold(json!(1), |inner, _| json!([inner]));
    let context = json!({ "namedAction": "messageBusiness", "deep": deep });
    let mut case = Case::new(&["a"]);
    case.context = Context::from_json_value(context, None).unwrap();
    let decision = Decision::Deny(action_refused());
    let entry = audit::append(&pool, &request(&case), &decision)
        .await
        .unwrap();
    // The log kept it whole, and not a note that it was too deep.
    assert!(entry.context.contains_key("deep"), "{entry:?}");

    let found = forbidden_since(&pool, UNIX_EPOCH, None).await.unwrap();

    let named = found.attempts[0].named_action.as_deref();
    assert_eq!(named, Some("messageBusiness"));
}
