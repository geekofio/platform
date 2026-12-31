//! Who may retire whom, and what a retirement does beside other writes or half done.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/retire.rs"]
mod tree;

use agent::*;
use books::*;
use common::any::agents;
use common::{code, session};
use geekofio_store::ledger::{self, LedgerError};
use sqlx::{AssertSqlSafe, PgPool};
use tree::*;

const BY_ITS_ROLE: &str = "agent_retirement_by_its_role";
const SUBTREE: [&str; 3] = ["lead", "worker", "leaf"];

#[sqlx::test(migrations = false)]
async fn each_role_retires_only_its_own(pool: PgPool) {
    let books = deep(pool).await;
    let owner = &books.owner;
    let replica = "set session_replication_role = replica; set role geekofio_";
    let gateway = session(owner, "set role geekofio_gateway").await;
    let steward = session(owner, "set role geekofio_steward").await;
    for (role, wrong) in [(&steward, "lead"), (&gateway, "boss")] {
        refused(
            role,
            retirement(wrong),
            PERMISSION_DENIED,
            Some(BY_ITS_ROLE),
        )
        .await;
    }
    for (role, wrong) in [("steward", "lead"), ("gateway", "boss")] {
        let setup = format!("{replica}{role}").leak();
        let role = session(owner, setup).await;
        refused(
            &role,
            retirement(wrong),
            PERMISSION_DENIED,
            Some(BY_ITS_ROLE),
        )
        .await;
    }
    for role in [&gateway, &steward] {
        denied(
            role,
            "insert into geekofio.agent_retirement (agent_id, reason) values (1, 'expired')",
        )
        .await;
        denied(role, "select geekofio.agent_send_up(1)").await;
    }
    // Only a retired top-level agent's money goes back to the funding source.
    let back = insert("return", &text("boss"), "funding", "1");
    refused(&gateway, back.clone(), CHECK_VIOLATION, Some(ROUTE)).await;
    denied(&steward, back).await;
    assert_eq!(retired(&books).await, pairs(&[]));

    ok(&gateway, retirement("lead")).await;
    ok(&steward, retirement("other")).await;

    assert_eq!(free(&books, SUBTREE).await, [0, 0, 0]);
    assert_eq!(
        free(&books, ["boss", "other", "stranger"]).await,
        [9_000, 0, 0]
    );
}

/// A trigger of the gateway's own runs at the depth the cascade does.
#[sqlx::test(migrations = false)]
async fn a_trigger_of_the_gateways_own_passes_no_rule(pool: PgPool) {
    let books = deep(pool).await;
    let from_a_trigger = |name: &str| {
        format!(
            "create temp table own (x int);
             create function pg_temp.own() returns trigger language plpgsql as $f$
             begin {}; return new; end $f$;
             create trigger own after insert on own
                 for each row execute function pg_temp.own();
             insert into own values (1)",
            retirement(name)
        )
    };
    let root = from_a_trigger("boss");
    refused(&books.gateway, root, PERMISSION_DENIED, Some(BY_ITS_ROLE)).await;

    ok(&books.gateway, from_a_trigger("peer")).await;

    assert_eq!(retired(&books).await, pairs(&[("peer", "parent")]));
}

/// Runs `second` while `first` is written and not yet committed, and returns how it ended.
async fn race(
    books: &Books,
    first: (&PgPool, String),
    second: (&PgPool, String),
) -> Option<String> {
    let mut holder = first.0.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(first.1))
        .execute(&mut *holder)
        .await
        .unwrap();
    let commit = async {
        until_blocked(&books.owner).await;
        holder.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(execute(second.0, second.1), commit);
    result.err().map(|error| {
        let constraint = error.as_database_error().and_then(|e| e.constraint());
        constraint.map_or_else(|| code(&error).unwrap(), str::to_owned)
    })
}

async fn assert_retired_once(books: &Books) {
    let names: Vec<_> = retired(books).await.into_iter().map(|r| r.0).collect();
    assert_eq!(names, SUBTREE);
    assert_eq!(free(books, SUBTREE).await, [0, 0, 0]);
    assert_eq!(free(books, ["boss"]).await, [9_000]);
}

async fn racing(pool: PgPool, first: &str, second: &str, ends: Option<&str>) {
    let books = deep(pool).await;
    let other = session(&books.owner, AS_GATEWAY).await;

    let ended = race(
        &books,
        (&books.gateway, retirement(first)),
        (&other, retirement(second)),
    )
    .await;

    assert_eq!(ended.as_deref(), ends);
    assert_retired_once(&books).await;
}

#[sqlx::test(migrations = false)]
async fn two_retirements_of_one_agent_return_the_money_once(pool: PgPool) {
    racing(pool, "lead", "lead", Some("agent_retirement_once")).await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_retired_behind_its_ancestor_is_already_retired(pool: PgPool) {
    racing(pool, "lead", "worker", Some("agent_retirement_once")).await;
}

#[sqlx::test(migrations = false)]
async fn an_ancestor_retired_behind_an_agent_takes_the_rest(pool: PgPool) {
    racing(pool, "worker", "lead", None).await;
}

#[sqlx::test(migrations = false)]
async fn two_sweeps_at_once_retire_once(pool: PgPool) {
    let books = deep(pool).await;
    for name in SUBTREE {
        expire(&books.owner, name).await;
    }
    let other = session(&books.owner, AS_GATEWAY).await;
    let sweep = "select geekofio.agent_retire_expired()".to_owned();

    let ended = race(&books, (&books.gateway, sweep.clone()), (&other, sweep)).await;

    assert_eq!(ended, None);
    assert_retired_once(&books).await;
}

/// Races `write` against the retirement of `lead`, in one order or the other. Whatever becomes
/// of the write, `boss` ends with all of the line's money but what was spent or is still held.
async fn beside(pool: PgPool, write: &str, write_first: bool) {
    let books = deep(pool).await;
    let worker = format!(
        "(select id from geekofio.ledger_account where agent_uid = '{}')",
        text("worker")
    );
    let held_before = format!(
        "insert into geekofio.model_reservation (account_id, token, amount_micros)
         values ({worker}, '\\x00000000000000000000000000000001', 300)"
    );
    let (write, refusal) = match write {
        // Behind a retirement its refusal turns on the moment, so each moment has its own test.
        "fund" => (
            insert("delegate", &text("lead"), &text("worker"), "100"),
            "",
        ),
        "cost" => (insert("cost", &text("leaf"), "cost", "100"), OVERDRAW),
        "reserve" => (held_before.replace("01'", "02'"), OVERDRAW),
        _ => {
            ok(&books.gateway, held_before).await;
            let settle = "insert into geekofio.model_settlement (reservation_id, amount_micros)
                          select id, 100 from geekofio.model_reservation";
            (settle.to_owned(), "")
        }
    };
    let other = session(&books.owner, AS_GATEWAY).await;
    let retire = retirement("lead");

    let ended = if write_first {
        race(&books, (&books.gateway, write), (&other, retire)).await
    } else {
        race(&books, (&books.gateway, retire), (&other, write)).await
    };

    let too_late = !write_first && !refusal.is_empty();
    assert_eq!(ended.as_deref(), too_late.then_some(refusal));
    assert_eq!(free(&books, SUBTREE).await, [0, 0, 0]);
    let spent = spent(&books).await;
    assert_eq!(free(&books, ["boss"]).await, [9_000 - spent]);
}

macro_rules! beside {
    ($($name:ident: $write:literal, $first:literal;)*) => {$(
        #[sqlx::test(migrations = false)]
        async fn $name(pool: PgPool) {
            beside(pool, $write, $first).await;
        }
    )*};
}

beside! {
    a_funding_in_flight_is_returned: "fund", true;
    a_cost_in_flight_is_not_returned: "cost", true;
    a_cost_behind_a_retirement_overdraws: "cost", false;
    a_reservation_in_flight_stays_held: "reserve", true;
    a_reservation_behind_a_retirement_overdraws: "reserve", false;
    a_settlement_in_flight_frees_what_it_left: "settle", true;
    a_settlement_behind_a_retirement_sends_up_what_it_left: "settle", false;
}

/// Holds whoever inserts into `table`, at the place a trigger of this name has among its
/// triggers, until the returned transaction ends.
async fn pause_at(
    owner: &PgPool,
    trigger: &str,
    table: &str,
    when: &str,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    ok(
        owner,
        format!(
            "create function public.paused() returns trigger language plpgsql as $$
             begin perform pg_catalog.pg_advisory_xact_lock_shared(99); return new; end $$;
             create trigger {trigger} before insert on geekofio.{table}
                 for each row when ({when}) execute function public.paused()"
        ),
    )
    .await;
    let mut pause = owner.begin().await.unwrap();
    sqlx::raw_sql("select pg_advisory_xact_lock(99)")
        .execute(&mut *pause)
        .await
        .unwrap();
    pause
}

fn funding_of_the_line() -> String {
    insert("delegate", &text("lead"), &text("worker"), "100")
}

fn refused_by(result: Result<(), sqlx::Error>) -> Option<String> {
    let error = result.err()?;
    let constraint = error.as_database_error().and_then(|e| e.constraint());
    Some(constraint.map_or_else(|| code(&error).unwrap(), str::to_owned))
}

/// Under way when the retirement is made, and asked about the receiver only once it has
/// committed.
#[sqlx::test(migrations = false)]
async fn a_funding_behind_a_retirement_is_refused(pool: PgPool) {
    let books = deep(pool).await;
    // By name, after `ledger_authorise` and before `ledger_receiver_may_act`.
    let held = "new.kind = 'delegate'";
    let pause = pause_at(&books.owner, "ledger_paused", "ledger_transaction", held).await;
    let other = session(&books.owner, AS_GATEWAY).await;
    let retire = async {
        until_blocked(&books.owner).await;
        ok(&books.gateway, retirement("lead")).await;
        pause.commit().await.unwrap();
    };

    let (funded, ()) = tokio::join!(execute(&other, funding_of_the_line()), retire);

    assert_eq!(
        refused_by(funded).as_deref(),
        Some("ledger_receiver_may_act")
    );
    assert_retired_once(&books).await;
}

/// The retirement holds the registry and no account yet, so the funding takes its rows and
/// finds the registry held.
#[sqlx::test(migrations = false)]
async fn a_funding_that_arrives_as_a_retirement_begins_is_busy(pool: PgPool) {
    let books = deep(pool).await;
    // After `agent_serialise`, which is a statement's trigger and so comes first.
    let (name, table) = ("agent_retirement_paused", "agent_retirement");
    let pause = pause_at(&books.owner, name, table, "true").await;
    let other = session(&books.owner, AS_GATEWAY).await;
    let funding = async {
        until_blocked(&books.owner).await;
        let funded = execute(&other, funding_of_the_line()).await;
        pause.commit().await.unwrap();
        funded
    };

    let (retired, funded) = tokio::join!(execute(&books.gateway, retirement("lead")), funding);

    retired.unwrap();
    assert_eq!(refused_by(funded).as_deref(), Some("ledger_registry_free"));
    assert_retired_once(&books).await;
}

/// It waits on the accounts and may wake before the registry's lock is let go, which the store
/// tries again.
#[sqlx::test(migrations = false)]
async fn a_funding_waiting_on_a_retirement_is_told_the_receiver_may_not_act(pool: PgPool) {
    let books = deep(pool).await;
    let other = session(&books.owner, AS_GATEWAY).await;
    let mut retiring = books.gateway.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(retirement("lead")))
        .execute(&mut *retiring)
        .await
        .unwrap();
    let commit = async {
        until_blocked(&books.owner).await;
        retiring.commit().await.unwrap();
    };
    let (lead, worker) = (text("lead"), text("worker"));
    let funding = ledger::delegate(&other, &lead, &worker, micros(100), "", None);

    let (funded, ()) = tokio::join!(funding, commit);

    assert!(matches!(funded, Err(LedgerError::Inactive)), "{funded:?}");
    assert_retired_once(&books).await;
}

/// Fails the return out of `lead`, the last of the cascade, after those below have moved.
const FAIL_LAST: &str = r#"
    create function public.planted() returns trigger language plpgsql as $$
    begin
        if exists (select from geekofio.ledger_account a
                    where a.id = new.from_account_id
                      and a.agent_uid = 'Geekofio::Agent::"lead"') then
            raise exception 'interrupted';
        end if;
        return new;
    end $$;
    create trigger planted before insert on geekofio.ledger_transaction
        for each row execute function public.planted()
"#;

async fn assert_nothing_done(books: &Books) {
    assert_eq!(retired(books).await, pairs(&[]));
    assert_eq!(free(books, SUBTREE).await, [3_000, 2_000, 1_000]);
    assert_eq!(free(books, ["boss"]).await, [3_000]);
}

#[sqlx::test(migrations = false)]
async fn a_cascade_or_a_sweep_interrupted_part_way_leaves_nothing(pool: PgPool) {
    let books = deep(pool).await;
    ok(&books.owner, FAIL_LAST).await;

    let retiring = agents::retire(&books.gateway, &uid("lead")).await;
    assert!(retiring.is_err());
    assert_nothing_done(&books).await;

    for name in SUBTREE {
        expire(&books.owner, name).await;
    }
    let sweeping = agents::retire_expired(&books.gateway).await;
    assert!(sweeping.is_err());
    assert_nothing_done(&books).await;

    ok(&books.owner, "drop function public.planted() cascade").await;
    agents::retire_expired(&books.gateway).await.unwrap();
    assert_retired_once(&books).await;
}

#[sqlx::test(migrations = false)]
async fn only_the_cascade_sends_a_top_level_agents_money_to_the_funding_source(pool: PgPool) {
    let books = deep(pool).await;
    // Retired with the cascade off, so that the account still holds its money.
    ok(
        &books.owner,
        "alter table geekofio.agent_retirement disable trigger agent_retirement_cascade",
    )
    .await;
    ok(&books.steward, retirement("other")).await;
    let back = insert("return", &text("other"), "funding", "300");

    refused(&books.gateway, back.clone(), CHECK_VIOLATION, Some(ROUTE)).await;

    ok(&books.owner, back).await;
}

#[sqlx::test(migrations = false)]
async fn a_subordinate_retired_before_it_starts_was_withdrawn(pool: PgPool) {
    let books = deep(pool).await;
    ok(&books.gateway, child("asked", "peer")).await;

    ok(&books.gateway, retirement("asked")).await;

    assert_eq!(retired(&books).await, pairs(&[("asked", "withdrawn")]));
}
