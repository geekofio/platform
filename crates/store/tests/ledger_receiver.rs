//! Money reaches only an agent that may act, and every agent has an account to take it.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::{Duration, Instant};

use agent::*;
use books::*;
use common::any::agents;
use common::session;
use geekofio_store::ledger::{self, LedgerError};
use geekofio_store::{StoreError, ledger::Micros};
use sqlx::{AssertSqlSafe, PgPool};

const MAY_ACT: &str = "ledger_receiver_may_act";
const RESTRICT_VIOLATION: &str = "23001";
const UNSUPPORTED: &str = "0A000";

fn assert_inactive<T: std::fmt::Debug>(result: Result<T, LedgerError>) {
    assert!(matches!(result, Err(LedgerError::Inactive)), "{result:?}");
}

fn assert_busy<T: std::fmt::Debug>(result: Result<T, LedgerError>) {
    assert!(matches!(result, Err(LedgerError::Busy)), "{result:?}");
}

/// Well inside the wait that a lock is given.
async fn at_once<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(2), work)
        .await
        .expect("waited for a lock")
}

async fn fund(books: &Books, to: &str) -> Result<(), LedgerError> {
    let given = ledger::fund(&books.steward, &text(to), micros(10), "", None).await;
    given.map(drop)
}

async fn delegate(books: &Books, from: &str, to: &str, amount: Micros) -> Result<(), LedgerError> {
    let (from, to) = (text(from), text(to));
    let given = ledger::delegate(&books.gateway, &from, &to, amount, "", None).await;
    given.map(drop)
}

async fn holds(books: &Books, name: &str) -> i64 {
    held(&books.owner, &text(name)).await
}

/// `org`, with 100 at each root, and under `boss` 60 passed to `lead` and 30 on to `worker`.
async fn moneyed(pool: PgPool) -> Books {
    let books = org(pool).await;
    ledger::set_cap(&books.steward, micros(i64::MAX))
        .await
        .unwrap();
    for root in ["boss", "other"] {
        ledger::fund(&books.steward, &text(root), micros(100), "", None)
            .await
            .unwrap();
    }
    delegate(&books, "boss", "lead", micros(60)).await.unwrap();
    delegate(&books, "lead", "worker", micros(30))
        .await
        .unwrap();
    books
}

/// Every agent with no account under its registered parent's.
async fn unaccounted(owner: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "select g.uid from geekofio.agent g
           left join geekofio.agent p on p.id = g.parent_id
           left join geekofio.ledger_account a on a.agent_uid = g.uid
           left join geekofio.ledger_account above on above.agent_uid = p.uid
          where a.id is null or a.parent_id is distinct from above.id
          order by g.id",
    )
    .fetch_all(owner)
    .await
    .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_new_root_can_be_funded_at_once(pool: PgPool) {
    let books = empty(pool).await;

    agents::create_root(&books.steward, &uid("boss"), true, tomorrow())
        .await
        .unwrap();
    fund(&books, "boss").await.unwrap();

    assert_eq!(holds(&books, "boss").await, 10);
    assert_eq!(unaccounted(&books.owner).await, [""; 0]);
}

#[sqlx::test(migrations = false)]
async fn a_second_create_is_refused_and_changes_nothing(pool: PgPool) {
    let books = empty(pool).await;
    let boss = uid("boss");
    let create = async || agents::create_root(&books.steward, &boss, false, tomorrow()).await;
    create().await.unwrap();
    fund(&books, "boss").await.unwrap();

    let again = create().await;

    assert!(matches!(again, Err(StoreError::AgentTaken(_))), "{again:?}");
    let accounts: i64 = sqlx::query_scalar(
        "select count(*) from geekofio.ledger_account where agent_uid is not null",
    )
    .fetch_one(&books.owner)
    .await
    .unwrap();
    assert_eq!(accounts, 1);
    assert_eq!(holds(&books, "boss").await, 10);
}

#[sqlx::test(migrations = false)]
async fn no_role_can_leave_an_agent_without_an_account(pool: PgPool) {
    let books = org(pool).await;
    let skips = [
        "alter table geekofio.agent disable trigger agent_open_account",
        "drop trigger agent_open_account on geekofio.agent",
        "set session_replication_role = replica",
        "delete from geekofio.ledger_account",
        "truncate geekofio.ledger_account cascade",
        "update geekofio.ledger_account set agent_uid = null",
        "insert into geekofio.ledger_account (agent_uid) values ('x')",
    ];
    for role in [&books.gateway, &books.steward] {
        for sql in skips {
            denied(role, sql).await;
        }
    }
    for sql in [skips[3], skips[4]] {
        refused(&books.owner, sql, RESTRICT_VIOLATION, None).await;
    }

    // A replica session skips ordinary triggers, and not this one.
    let replica = session(&books.owner, "set session_replication_role = replica").await;
    ok(&replica, root("third", false, "now() + interval '1 hour'")).await;
    ok(&replica, child("fourth", "third")).await;
    assert_eq!(unaccounted(&books.owner).await, [""; 0]);
}

#[sqlx::test(migrations = false)]
async fn an_agent_that_may_not_act_is_given_nothing(pool: PgPool) {
    let books = moneyed(pool).await;
    // Proposed and not yet activated.
    ok(&books.gateway, child("pending", "lead")).await;
    assert_inactive(delegate(&books, "lead", "pending", micros(1)).await);
    ok(&books.gateway, activation("pending")).await;
    delegate(&books, "lead", "pending", micros(1))
        .await
        .unwrap();

    ok(&books.gateway, retirement("lead")).await;
    // Retired itself, and below a retired one.
    assert_inactive(delegate(&books, "boss", "lead", micros(1)).await);
    assert_inactive(delegate(&books, "lead", "worker", micros(1)).await);
    ok(&books.steward, retirement("other")).await;
    assert_inactive(fund(&books, "other").await);
    assert_inactive(delegate(&books, "other", "stranger", micros(1)).await);

    fund(&books, "boss").await.unwrap();
    delegate(&books, "boss", "peer", micros(1)).await.unwrap();
    // What the retired had is back above them.
    assert_eq!(holds(&books, "lead").await, 0);
    assert_eq!(holds(&books, "worker").await, 0);
    assert_eq!(holds(&books, "other").await, 0);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn an_expired_agent_is_given_nothing(pool: PgPool) {
    let books = moneyed(pool).await;

    expire(&books.owner, "other").await;
    assert_inactive(fund(&books, "other").await);
    // Only the parent is past, which the registry's own rules never leave.
    expire(&books.owner, "lead").await;
    assert_inactive(delegate(&books, "lead", "worker", micros(1)).await);
    assert_inactive(delegate(&books, "boss", "lead", micros(1)).await);

    fund(&books, "boss").await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_line_that_is_broken_gives_nothing(pool: PgPool) {
    let books = moneyed(pool).await;
    delegate(&books, "boss", "peer", micros(1)).await.unwrap();
    // An ancestor that was never activated.
    tamper(
        &books.owner,
        &format!(
            "delete from geekofio.agent_activation where agent_id = {}",
            agent_id("lead")
        ),
    )
    .await;
    assert_inactive(delegate(&books, "lead", "worker", micros(1)).await);

    // A line that never reaches a root, then an account with no agent at all.
    let orphan = format!(
        "update geekofio.agent set parent_id = 0 where id = {}",
        agent_id("peer")
    );
    tamper(&books.owner, &orphan).await;
    assert_inactive(delegate(&books, "boss", "peer", micros(1)).await);
    let gone = format!("delete from geekofio.agent where uid = '{}'", text("other"));
    tamper(&books.owner, &gone).await;
    assert_inactive(fund(&books, "other").await);
}

#[sqlx::test(migrations = false)]
async fn money_still_comes_back_and_costs_are_still_recorded(pool: PgPool) {
    let books = moneyed(pool).await;
    // Expired and not yet swept, so it still holds its money.
    expire(&books.owner, "lead").await;
    let gateway = &books.gateway;
    let (boss, lead, worker) = (text("boss"), text("lead"), text("worker"));

    ledger::record_cost(gateway, &worker, micros(5), "incurred")
        .await
        .unwrap();
    ledger::record_simulated_pay(gateway, &worker, micros(5), "", None)
        .await
        .unwrap();
    // Into an agent that may not act, which is the only way up for what is below it.
    ledger::give_back(gateway, &worker, &lead, micros(20), "", None)
        .await
        .unwrap();
    ledger::give_back(gateway, &lead, &boss, micros(50), "", None)
        .await
        .unwrap();

    assert_eq!(holds(&books, "boss").await, 90);
    assert_eq!(spent(&books).await, 5);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn raw_inserts_and_replica_sessions_are_asked_too(pool: PgPool) {
    let books = moneyed(pool).await;
    ok(&books.gateway, retirement("lead")).await;
    let replica = session(&books.owner, "set session_replication_role = replica").await;
    let give = |kind: &str, from: &str, to: &str| insert(kind, from, to, "1");
    let fund = |to: &str| give("fund", "funding", &text(to));
    let down = give("delegate", &text("boss"), &text("lead"));

    ok(&books.steward, retirement("other")).await;
    for owner in [&books.owner, &replica] {
        refused(owner, down.clone(), CHECK_VIOLATION, Some(MAY_ACT)).await;
        refused(owner, fund("other"), CHECK_VIOLATION, Some(MAY_ACT)).await;
    }
    refused(
        &books.steward,
        fund("other"),
        CHECK_VIOLATION,
        Some(MAY_ACT),
    )
    .await;
    refused(&books.gateway, down, CHECK_VIOLATION, Some(MAY_ACT)).await;
    ok(&books.steward, fund("boss")).await;
}

#[sqlx::test(migrations = false)]
async fn money_is_given_at_read_committed_only(pool: PgPool) {
    let books = moneyed(pool).await;
    for level in ["repeatable read", "serializable"] {
        let strict = |role: &str, sql: String| {
            format!("begin isolation level {level}; set local role {role}; {sql}; commit")
        };
        let fund = insert("fund", "funding", &text("boss"), "1");
        let down = insert("delegate", &text("boss"), &text("lead"), "1");
        for sql in [
            strict("geekofio_steward", fund),
            strict("geekofio_gateway", down),
        ] {
            let own = pool_of(&books.owner, "reset role", 1).await;
            refused(&own, sql, UNSUPPORTED, None).await;
        }
        let back = insert("return", &text("lead"), &text("boss"), "1");
        ok(&books.owner, strict("geekofio_gateway", back)).await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_funding_that_meets_a_retirement_waits_for_it_to_end(pool: PgPool) {
    let books = moneyed(pool).await;
    let owner = &books.owner;
    let second = session(owner, "reset role").await;

    for (retired, to) in [("other", "other"), ("lead", "worker")] {
        let (name, above) = (text(to), text("lead"));
        let funding = async || match to {
            "other" => ledger::fund(&second, &name, micros(1), "", None).await,
            _ => ledger::delegate(&second, &above, &name, micros(1), "", None).await,
        };
        for commits in [false, true] {
            // Holds the registry's lock until it ends.
            let role = match retired {
                "other" => &books.steward,
                _ => &books.gateway,
            };
            let mut retiring = role.begin().await.unwrap();
            sqlx::raw_sql(AssertSqlSafe(retirement(retired)))
                .execute(&mut *retiring)
                .await
                .unwrap();

            // The retirement holds the accounts its money moves through.
            let end = async {
                until_blocked(owner).await;
                if commits {
                    retiring.commit().await.unwrap();
                } else {
                    retiring.rollback().await.unwrap();
                }
            };
            let (funded, ()) = tokio::join!(funding(), end);

            if commits {
                assert_inactive(funded);
            } else {
                funded.unwrap();
            }
        }
    }
    assert_eq!(holds(&books, "other").await, 0);
    assert_eq!(holds(&books, "worker").await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_cost_does_not_queue_behind_a_delegation_that_meets_the_registry_held(pool: PgPool) {
    let books = moneyed(pool).await;
    let mut holder = books.owner.begin().await.unwrap();
    sqlx::raw_sql("select pg_advisory_xact_lock(hashtextextended('geekofio.agent', 0))")
        .execute(&mut *holder)
        .await
        .unwrap();
    let spender = pool_of(&books.owner, AS_GATEWAY, 1).await;
    let lead = text("lead");
    let cost = async {
        // Long enough for the delegation to hold its accounts, if it is going to keep them, and
        // short enough that it is still trying.
        tokio::time::sleep(Duration::from_millis(100)).await;
        at_once(ledger::record_cost(&spender, &lead, micros(1), "")).await
    };

    let (down, cost) = tokio::join!(delegate(&books, "boss", "lead", micros(1)), cost);

    assert_busy(down);
    cost.unwrap();
    holder.rollback().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_retirement_that_waits_on_a_funding_leaves_it_made(pool: PgPool) {
    let books = moneyed(pool).await;
    let owner = &books.owner;
    let mut funding = books.steward.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(insert(
        "fund",
        "funding",
        &text("other"),
        "1",
    )))
    .execute(&mut *funding)
    .await
    .unwrap();
    let other = uid("other");
    let commit = async {
        until_blocked(owner).await;
        funding.commit().await.unwrap();
    };

    let steward = pool_of(owner, AS_STEWARD, 1).await;
    let (retired, ()) = tokio::join!(agents::retire(&steward, &other), commit);

    retired.unwrap();
    // The retirement took back what the funding gave.
    assert_eq!(holds(&books, "other").await, 0);
    assert_inactive(fund(&books, "other").await);
}

#[sqlx::test(migrations = false)]
async fn two_delegations_do_not_wait_for_one_another(pool: PgPool) {
    let books = moneyed(pool).await;
    let mut held_open = books.gateway.begin().await.unwrap();
    let first = insert("delegate", &text("boss"), &text("lead"), "1");
    sqlx::raw_sql(AssertSqlSafe(first))
        .execute(&mut *held_open)
        .await
        .unwrap();
    let other = pool_of(&books.owner, AS_GATEWAY, 1).await;

    ledger::delegate(
        &other,
        &text("other"),
        &text("stranger"),
        micros(1),
        "",
        None,
    )
    .await
    .unwrap();

    held_open.commit().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_delegation_does_not_wait_for_a_row_that_only_refers_to_its_account(pool: PgPool) {
    let books = moneyed(pool).await;
    // What a foreign key takes on the accounts a new transaction or subordinate names.
    let mut referring = books.owner.begin().await.unwrap();
    sqlx::raw_sql("select from geekofio.ledger_account for key share")
        .execute(&mut *referring)
        .await
        .unwrap();

    delegate(&books, "boss", "lead", micros(1)).await.unwrap();

    referring.commit().await.unwrap();
}

/// Counts the tries at a transfer in a sequence, which no rollback takes back, and lets each
/// try after the first wait at a gate.
async fn count_tries(owner: &PgPool) {
    ok(
        owner,
        "create sequence public.tries;
         create function public.try_counted() returns trigger
           language plpgsql security definer as $$
           begin
             if nextval('public.tries') > 1 then
               perform pg_advisory_xact_lock(77);
             end if;
             return new;
           end $$;
         create trigger aaa before insert on geekofio.ledger_transaction
           for each row execute function public.try_counted()",
    )
    .await;
}

async fn tries(owner: &PgPool) -> i64 {
    sqlx::query_scalar("select case when is_called then last_value else 0 end from public.tries")
        .fetch_one(owner)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_funding_is_made_by_a_later_try_once_the_registry_is_free(pool: PgPool) {
    let books = moneyed(pool).await;
    let owner = &books.owner;
    count_tries(owner).await;
    let mut registry = owner.begin().await.unwrap();
    sqlx::raw_sql("select pg_advisory_xact_lock(hashtextextended('geekofio.agent', 0))")
        .execute(&mut *registry)
        .await
        .unwrap();
    let mut gate = owner.begin().await.unwrap();
    sqlx::raw_sql("select pg_advisory_xact_lock(77)")
        .execute(&mut *gate)
        .await
        .unwrap();
    let release = async {
        // The second try is at the gate, so the first has been refused.
        until_blocked(owner).await;
        registry.commit().await.unwrap();
        gate.commit().await.unwrap();
    };

    let (funding, ()) = tokio::join!(fund(&books, "boss"), release);

    funding.unwrap();
    assert_eq!(tries(owner).await, 2);
    assert_eq!(holds(&books, "boss").await, 50);
}

#[sqlx::test(migrations = false)]
async fn a_registry_held_throughout_is_tried_four_times_and_no_more(pool: PgPool) {
    let books = moneyed(pool).await;
    count_tries(&books.owner).await;
    let mut registry = books.owner.begin().await.unwrap();
    sqlx::raw_sql("select pg_advisory_xact_lock(hashtextextended('geekofio.agent', 0))")
        .execute(&mut *registry)
        .await
        .unwrap();

    let started = Instant::now();
    assert_busy(at_once(fund(&books, "boss")).await);

    assert!(started.elapsed() >= Duration::from_millis(350));
    assert_eq!(tries(&books.owner).await, 4);
    assert_busy(at_once(delegate(&books, "boss", "lead", micros(1))).await);
    assert_eq!(tries(&books.owner).await, 8);
    registry.rollback().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn any_other_refusal_is_not_tried_again(pool: PgPool) {
    let books = moneyed(pool).await;
    count_tries(&books.owner).await;
    ok(&books.steward, retirement("other")).await;
    let before = tries(&books.owner).await;

    assert_inactive(fund(&books, "other").await);
    assert_overdraws(delegate(&books, "boss", "lead", micros(1000)).await);

    // Had either been made again, the second try would have been counted.
    assert_eq!(tries(&books.owner).await - before, 2);
}

#[sqlx::test(migrations = false)]
async fn a_funding_gives_up_on_an_account_that_stays_held(pool: PgPool) {
    let books = moneyed(pool).await;
    let mut holder = books.owner.begin().await.unwrap();
    sqlx::raw_sql("select from geekofio.ledger_account for no key update")
        .execute(&mut *holder)
        .await
        .unwrap();

    let waits = async {
        let funding = fund(&books, "boss").await;
        let down = delegate(&books, "boss", "lead", micros(1)).await;
        (funding, down)
    };
    let (funding, down) = tokio::time::timeout(Duration::from_secs(30), waits)
        .await
        .expect("the wait for an account has no end");

    assert_busy(funding);
    assert_busy(down);
    holder.rollback().await.unwrap();
    fund(&books, "boss").await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn an_agent_that_expires_during_the_wait_for_its_account_takes_nothing(pool: PgPool) {
    let books = moneyed(pool).await;
    let owner = &books.owner;
    ok(
        &books.steward,
        root("brief", false, "clock_timestamp() + interval '3 seconds'"),
    )
    .await;
    let mut holder = owner.begin().await.unwrap();
    // A shared lock, so that only a lock the balance's update needs waits on it.
    let row = format!(
        "select from geekofio.ledger_account where agent_uid = '{}' for share",
        text("brief")
    );
    sqlx::raw_sql(AssertSqlSafe(row))
        .execute(&mut *holder)
        .await
        .unwrap();
    let steward = pool_of(owner, AS_STEWARD, 1).await;
    let brief = text("brief");
    let release = async {
        until_blocked(owner).await;
        let past = format!(
            "select pg_sleep_until(expires_at + interval '100 milliseconds')
               from geekofio.agent where id = {}",
            agent_id("brief")
        );
        ok(owner, past).await;
        holder.commit().await.unwrap();
    };

    let (funding, ()) = tokio::join!(ledger::fund(&steward, &brief, micros(1), "", None), release);

    assert_inactive(funding);
}

#[sqlx::test(migrations = false)]
async fn a_delegation_locks_the_older_account_first(pool: PgPool) {
    let books = moneyed(pool).await;
    // Rewrites `boss` after `lead`, so heap order and id order differ.
    fund(&books, "boss").await.unwrap();
    // A sequential scan reads in heap order, where an index would read in id order.
    let scanning = session(
        &books.owner,
        "set role geekofio_gateway; set enable_indexscan = off; set enable_bitmapscan = off",
    )
    .await;
    let lock = |name: &str, wait: &str| {
        AssertSqlSafe(format!(
            "select from geekofio.ledger_account where agent_uid = '{}' for no key update {wait}",
            text(name)
        ))
    };
    let mut holder = books.owner.begin().await.unwrap();
    sqlx::raw_sql(lock("boss", ""))
        .execute(&mut *holder)
        .await
        .unwrap();
    let probe = async {
        until_blocked(&books.owner).await;
        // A delegation that took the child first would hold it here, and could deadlock.
        sqlx::raw_sql(lock("lead", "nowait"))
            .execute(&mut *holder)
            .await
            .unwrap();
        holder.commit().await.unwrap();
    };
    let (boss, lead) = (text("boss"), text("lead"));
    let down = ledger::delegate(&scanning, &boss, &lead, micros(1), "", None);

    let (down, ()) = tokio::join!(down, probe);

    down.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_delegation_ahead_of_a_retirement_at_a_row_gives_way_to_it(pool: PgPool) {
    let books = moneyed(pool).await;
    let owner = &books.owner;
    let mut holder = owner.begin().await.unwrap();
    let row = format!(
        "select from geekofio.ledger_account where agent_uid = '{}' for no key update",
        text("lead")
    );
    sqlx::raw_sql(AssertSqlSafe(row))
        .execute(&mut *holder)
        .await
        .unwrap();
    let spender = pool_of(owner, AS_GATEWAY, 1).await;
    let (boss, lead) = (text("boss"), text("lead"));
    let retired = uid("lead");
    let release = async {
        // The delegation and then the retirement, each waiting for a lock.
        let waiting = "select pg_catalog.count(*) from pg_catalog.pg_stat_activity
                        where datname = current_database() and wait_event_type = 'Lock'";
        for _ in 0..1000 {
            let count: i64 = sqlx::query_scalar(waiting).fetch_one(owner).await.unwrap();
            if count == 2 {
                holder.commit().await.unwrap();
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the delegation and the retirement did not both wait");
    };
    let retire = async {
        until_blocked(owner).await;
        agents::retire(&books.gateway, &retired).await
    };

    let down = ledger::delegate(&spender, &boss, &lead, micros(1), "", None);
    let (down, retirement, ()) = tokio::join!(down, retire, release);

    retirement.unwrap();
    assert_inactive(down);
}
