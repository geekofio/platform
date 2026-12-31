//! Retiring an agent retires all below it and returns what they have free, an expired agent is
//! retired by the sweep, and each retirement is logged once.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/reservation.rs"]
mod money;
#[path = "common/retire.rs"]
mod tree;

use agent::*;
use books::*;
use common::any::agents;
use common::audit::{append, assert_sound, try_append};
use common::backdate;
use geekofio_store::StoreError;
use geekofio_store::reservation::{self, MIN_CLOSE_AGE};
use money::{reserve, settle};
use sqlx::PgPool;
use tree::*;

const SUBTREE: [&str; 3] = ["lead", "worker", "leaf"];

/// Who gave what to whom at retirement, in the order it was recorded.
async fn returns(books: &Books) -> Vec<(String, String, i64)> {
    sqlx::query_as(
        r#"select coalesce(pg_catalog.split_part(f.agent_uid, '"', 2), f.kind),
                  coalesce(pg_catalog.split_part(t.agent_uid, '"', 2), t.kind), m.amount_micros
             from geekofio.ledger_transaction m
             join geekofio.ledger_account f on f.id = m.from_account_id
             join geekofio.ledger_account t on t.id = m.to_account_id
            where m.kind = 'return'
            order by m.id"#,
    )
    .fetch_all(&books.owner)
    .await
    .unwrap()
}

fn moved(from: &str, to: &str, amount: i64) -> (String, String, i64) {
    (from.to_owned(), to.to_owned(), amount)
}

#[sqlx::test(migrations = false)]
async fn a_middle_agent_takes_its_line_with_it_and_the_free_money_comes_up(pool: PgPool) {
    let books = deep(pool).await;
    assert_eq!(free(&books, ["boss", "peer"]).await, [3_000, 1_000]);
    assert_eq!(free(&books, SUBTREE).await, [3_000, 2_000, 1_000]);
    let funding = held(&books.gateway, "funding").await;

    agents::retire(&books.gateway, &uid("lead")).await.unwrap();

    assert_eq!(
        retired(&books).await,
        pairs(&[
            ("lead", "parent"),
            ("worker", "ancestor"),
            ("leaf", "ancestor")
        ])
    );
    assert_eq!(free(&books, SUBTREE).await, [0, 0, 0]);
    assert_eq!(free(&books, ["boss", "peer"]).await, [9_000, 1_000]);
    assert_eq!(held(&books.gateway, "funding").await, funding);
    assert_eq!(
        returns(&books).await,
        [
            moved("leaf", "worker", 1_000),
            moved("worker", "lead", 3_000),
            moved("lead", "boss", 6_000),
        ]
    );
    let leaf = agents::chain(&books.gateway, &uid("leaf")).await;
    assert!(matches!(leaf, Err(StoreError::AgentRetired(_))), "{leaf:?}");
}

#[sqlx::test(migrations = false)]
async fn a_top_level_agents_money_goes_back_to_the_funding_source(pool: PgPool) {
    let books = deep(pool).await;
    assert_eq!(held(&books.gateway, "funding").await, -10_500);

    agents::retire(&books.steward, &uid("boss")).await.unwrap();

    assert_eq!(
        retired(&books).await,
        pairs(&[
            ("boss", "lease_holder"),
            ("lead", "ancestor"),
            ("worker", "ancestor"),
            ("peer", "ancestor"),
            ("leaf", "ancestor"),
        ])
    );
    assert_eq!(free(&books, SUBTREE).await, [0, 0, 0]);
    assert_eq!(free(&books, ["boss", "peer"]).await, [0, 0]);
    assert_eq!(free(&books, ["other", "stranger"]).await, [300, 200]);
    assert_eq!(held(&books.gateway, "funding").await, -500);
}

#[sqlx::test(migrations = false)]
async fn one_statement_that_retires_several_of_a_line_strands_nothing(pool: PgPool) {
    let books = deep(pool).await;
    let sql = format!(
        "insert into geekofio.agent_retirement (agent_id)
         select id from geekofio.agent where uid in ('{}', '{}', '{}') order by id",
        text("lead"),
        text("worker"),
        text("leaf")
    );

    ok(&books.gateway, sql).await;

    assert_eq!(free(&books, SUBTREE).await, [0, 0, 0]);
    assert_eq!(free(&books, ["boss"]).await, [9_000]);
}

#[sqlx::test(migrations = false)]
async fn open_reservations_stay_counted_and_their_rest_goes_up_when_they_close(pool: PgPool) {
    let books = deep(pool).await;
    let first = reserve(&books.gateway, &text("worker"), 500).await.unwrap();
    let dead = reserve(&books.gateway, &text("leaf"), 400).await.unwrap();
    backdate(&books.owner, dead.0, MIN_CLOSE_AGE * 2).await;
    // An active agent keeps what a settlement frees.
    let kept = reserve(&books.gateway, &text("peer"), 100).await.unwrap();
    settle(&books.gateway, kept, 10).await.unwrap();
    assert_eq!(free(&books, ["peer", "boss"]).await, [990, 3_000]);

    agents::retire(&books.gateway, &uid("lead")).await.unwrap();

    assert_eq!(free(&books, SUBTREE).await, [0, 0, 0]);
    assert_eq!(free(&books, ["boss"]).await, [8_100]);
    assert_eq!(spent(&books).await, 910);

    settle(&books.gateway, first, 200).await.unwrap();

    assert_eq!(
        free(&books, ["boss", "worker", "lead"]).await,
        [8_400, 0, 0]
    );

    reservation::close(&books.steward, dead, "the process died")
        .await
        .unwrap();

    assert_eq!(
        free(&books, ["boss", "leaf", "worker"]).await,
        [8_800, 0, 0]
    );
    assert_eq!(spent(&books).await, 210);
}

#[sqlx::test(migrations = false)]
async fn the_sweep_retires_what_has_expired_and_only_that(pool: PgPool) {
    let books = deep(pool).await;
    agents::retire_expired(&books.gateway).await.unwrap();
    assert_eq!(retired(&books).await, pairs(&[]));

    for name in ["worker", "leaf", "other", "stranger"] {
        expire(&books.owner, name).await;
    }
    denied(&books.steward, "select geekofio.agent_retire_expired()").await;
    agents::retire_expired(&books.gateway).await.unwrap();
    agents::retire_expired(&books.gateway).await.unwrap();

    assert_eq!(
        retired(&books).await,
        pairs(&[
            ("other", "expired"),
            ("worker", "expired"),
            ("stranger", "expired"),
            ("leaf", "expired"),
        ])
    );
    assert_eq!(
        free(&books, ["lead", "worker", "leaf"]).await,
        [6_000, 0, 0]
    );
    assert_eq!(free(&books, ["other", "stranger"]).await, [0, 0]);
    assert_eq!(held(&books.gateway, "funding").await, -10_000);
    for name in ["worker", "leaf"] {
        let chain = agents::chain(&books.gateway, &uid(name)).await;
        assert!(
            matches!(chain, Err(StoreError::AgentExpired(_))),
            "{chain:?}"
        );
    }
}

/// The action, resource, context and chain length of every entry.
async fn entries(books: &Books) -> Vec<(String, String, String, i32)> {
    sqlx::query_as(
        r#"select pg_catalog.split_part(action, '"', 2),
                  pg_catalog.split_part(resource, '"', 2), context::text,
                  pg_catalog.cardinality(chain)
             from geekofio.audit_entry order by sequence"#,
    )
    .fetch_all(&books.owner)
    .await
    .unwrap()
}

async fn kinds(books: &Books) -> String {
    sqlx::query_scalar(
        "select pg_catalog.concat(
             (select pg_catalog.string_agg(k::text, ',' order by k::text)
                from geekofio.agent_kind k),
             (select pg_catalog.string_agg(a::text, ',' order by a::text)
                from geekofio.agent_kind_action a),
             (select pg_catalog.string_agg(p::text, ',' order by p::text)
                from geekofio.agent_kind_approval p),
             (select pg_catalog.count(*) from geekofio.agent_kind_retirement))",
    )
    .fetch_one(&books.owner)
    .await
    .unwrap()
}

#[sqlx::test(migrations = false)]
async fn each_retirement_is_logged_once_in_the_order_made(pool: PgPool) {
    let books = deep(pool).await;
    let before = kinds(&books).await;
    agents::retire(&books.gateway, &uid("lead")).await.unwrap();
    agents::retire(&books.steward, &uid("other")).await.unwrap();

    append(&books.gateway).await;
    append(&books.gateway).await;

    let logged = entries(&books).await;
    let retirements: Vec<_> = logged.iter().filter(|e| e.0 == "retireAgent").collect();
    let order: Vec<_> = retirements.iter().map(|e| e.1.as_str()).collect();
    assert_eq!(order, ["lead", "worker", "leaf", "other", "stranger"]);
    assert_eq!(logged.len(), 7);
    let reasons = ["parent", "ancestor", "ancestor", "lease_holder", "ancestor"];
    for (entry, reason) in retirements.iter().zip(reasons) {
        assert_eq!(entry.3, 0, "{entry:?}");
        let said = format!(r#"["reason","string","{reason}"]"#);
        assert!(entry.2.contains(&said), "{}", entry.2);
    }
    assert_sound(&books.gateway).await;
    assert_eq!(kinds(&books).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_retirement_the_log_cannot_read_fails_the_append(pool: PgPool) {
    let books = deep(pool).await;
    agents::retire(&books.gateway, &uid("peer")).await.unwrap();
    let rename = |from: &str, to: &str| {
        format!("update geekofio.agent set uid = '{to}' where uid = '{from}'")
    };
    tamper(&books.owner, &rename(&text("peer"), "no uid")).await;

    let error = try_append(&books.gateway).await;

    assert!(matches!(error, Err(StoreError::Row { .. })), "{error:?}");
    assert_eq!(entries(&books).await.len(), 0);

    tamper(&books.owner, &rename("no uid", &text("peer"))).await;
    append(&books.gateway).await;
    assert_eq!(entries(&books).await.len(), 2);
}

#[sqlx::test(migrations = false)]
async fn a_statement_that_skips_an_agent_of_a_line_strands_nothing(pool: PgPool) {
    let books = deep(pool).await;
    let sql = format!(
        "insert into geekofio.agent_retirement (agent_id)
         select id from geekofio.agent where uid in ('{}', '{}') order by id",
        text("lead"),
        text("leaf")
    );

    ok(&books.gateway, sql).await;

    assert_eq!(free(&books, SUBTREE).await, [0, 0, 0]);
    assert_eq!(free(&books, ["boss"]).await, [9_000]);
}

/// The account is short by what the charge passed what it had, which is nothing once the money
/// has gone back.
#[sqlx::test(migrations = false)]
async fn a_charge_above_its_reservation_after_retirement_leaves_the_account_short(pool: PgPool) {
    let books = deep(pool).await;
    let held = reserve(&books.gateway, &text("worker"), 100).await.unwrap();
    agents::retire(&books.gateway, &uid("lead")).await.unwrap();
    assert_eq!(free(&books, ["boss"]).await, [8_900]);

    settle(&books.gateway, held, 150).await.unwrap();

    assert_eq!(free(&books, ["worker", "boss"]).await, [-50, 8_900]);
}

#[sqlx::test(migrations = false)]
async fn a_late_charge_on_a_closed_reservation_is_short_the_whole_of_it(pool: PgPool) {
    let books = deep(pool).await;
    let dead = reserve(&books.gateway, &text("worker"), 100).await.unwrap();
    backdate(&books.owner, dead.0, MIN_CLOSE_AGE * 2).await;
    agents::retire(&books.gateway, &uid("lead")).await.unwrap();
    reservation::close(&books.steward, dead, "the process died")
        .await
        .unwrap();
    assert_eq!(free(&books, ["worker", "boss"]).await, [0, 9_000]);

    reservation::record(&books.gateway, dead, &money::charge(70))
        .await
        .unwrap();

    assert_eq!(free(&books, ["worker", "boss"]).await, [-70, 9_000]);
}

#[sqlx::test(migrations = false)]
async fn an_overrun_account_in_the_line_takes_what_it_lacks_from_below(pool: PgPool) {
    let books = deep(pool).await;
    let held = reserve(&books.gateway, &text("worker"), 100).await.unwrap();
    settle(&books.gateway, held, 2_500).await.unwrap();
    assert_eq!(free(&books, ["worker"]).await, [-500]);

    agents::retire(&books.gateway, &uid("lead")).await.unwrap();

    assert_eq!(free(&books, SUBTREE).await, [0, 0, 0]);
    assert_eq!(free(&books, ["boss"]).await, [6_500]);
}

#[sqlx::test(migrations = false)]
async fn a_parent_and_child_that_expire_together_are_both_expired(pool: PgPool) {
    let books = deep(pool).await;
    let line = SUBTREE.map(|name| format!("'{}'", text(name))).join(", ");
    let together = format!(
        "update geekofio.agent
            set expires_at = (select max(created_at) from geekofio.agent)
                             + interval '1 microsecond'
          where uid in ({line})"
    );
    tamper(&books.owner, &together).await;

    agents::retire_expired(&books.gateway).await.unwrap();

    assert_eq!(
        retired(&books).await,
        pairs(&[
            ("lead", "expired"),
            ("worker", "expired"),
            ("leaf", "expired")
        ])
    );
    assert_eq!(free(&books, ["boss"]).await, [9_000]);
}
