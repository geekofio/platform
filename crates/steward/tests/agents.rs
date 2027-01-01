//! Root agents, the tree and their allowances.

mod common;

use std::time::SystemTime;

use common::store::DAY;
use common::store::any::{ACTIONS, agents};
use common::store::approval::{AS_GATEWAY, AS_STEWARD};
use common::*;
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_steward::{DONE, UNTRUSTED, USAGE};
use geekofio_store::ledger::{self, Account};
use sqlx::PgPool;

fn uid(name: &str) -> EntityUid {
    format!(r#"Geekofio::Agent::"{name}""#).parse().unwrap()
}

/// A root that may do everything, so that any subordinate can be registered under it.
async fn create(pool: &PgPool, name: &str) {
    let actions = format!("--actions={}", ACTIONS.join(","));
    let line = [
        "agents",
        "create-root",
        name,
        "--expires",
        "2099-12-31",
        "--kind=any",
        &actions,
        "--yes",
    ];
    done(pool, &line).await;
}

async fn balance(pool: &PgPool, name: &str) -> i64 {
    let name = uid(name).to_string();
    ledger::balance(pool, Account::Agent(&name)).await.unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_root_is_created_as_asked(pool: PgPool) {
    migrate(&pool).await;
    let line = [
        "agents",
        "create-root",
        "boss",
        "--expires",
        "2099-12-31",
        "--orchestrator",
        "--kind=lead",
        "--actions=writeTask,readTask",
    ];
    let before = rows(&pool).await;
    let output = refused(&pool, &line, "add --yes").await;
    assert_eq!(
        output.out,
        "create Geekofio::Agent::\"boss\" as the orchestrator, a root agent, expiring \
         2100-01-01 00:00:00 UTC\nof this kind, which creating it approves:\n\
         \x20 kind      | lead\n\x20 may       | readTask, writeTask\n\
         an agent's entry never changes, and nor does a kind\n"
    );
    assert_eq!(rows(&pool).await, before);

    let out = done(&pool, &[&line[..], &["--yes"]].concat()).await;
    assert!(
        out.ends_with(
            "created Geekofio::Agent::\"boss\"\nit has nothing until a spending cap is set and \
             `allowance set` gives it an allowance\n"
        ),
        "{out}"
    );
    let gateway = session(&pool, AS_GATEWAY).await;
    let chain = agents::chain(&gateway, &uid("boss")).await.unwrap();
    assert!(chain.agents()[0].orchestrator);

    create(&pool, "other").await;
    let chain = agents::chain(&gateway, &uid("other")).await.unwrap();
    assert!(!chain.agents()[0].orchestrator);
}

#[sqlx::test(migrations = false)]
async fn a_root_the_registry_will_not_take_is_refused(pool: PgPool) {
    migrate(&pool).await;
    let create = |name: &'static str, date: &'static str| {
        [
            "agents",
            "create-root",
            name,
            "--expires",
            date,
            "--kind=reader",
            "--actions=readTask",
            "--yes",
        ]
    };
    let second = |name| [&create(name, "2099-01-01")[..], &["--orchestrator"]].concat();
    done(&pool, &second("boss")).await;
    let before = rows(&pool).await;
    let again = create("boss", "2099-01-01");
    refused(&pool, &again, "already registered").await;
    refused(&pool, &second("two"), "already an orchestrator").await;
    refused(&pool, &create("late", "2001-01-01"), "expired").await;
    for line in [create("a\"b", "2099-01-01"), create("late", "2099-02-30")] {
        assert_eq!(tool(&pool, &line).await.code, USAGE, "{line:?}");
    }
    assert_eq!(rows(&pool).await, before);
}

/// The depth, name and status of each agent listed, in order.
fn listed(out: &str) -> Vec<String> {
    let lines: Vec<&str> = out.lines().collect();
    lines
        .windows(3)
        .filter(|three| three[0].starts_with("depth "))
        .map(|three| {
            let name = three[2].rsplit("::").next().unwrap().trim_matches('"');
            let status = three[1].split(", until").next().unwrap();
            format!("{} {name} {status}", &three[0][6..])
        })
        .collect()
}

#[sqlx::test(migrations = false)]
async fn the_tree_shows_who_may_act(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    for name in ["boss", "old", "gone"] {
        create(&pool, name).await;
    }
    let expires = SystemTime::now() + DAY;
    for (parent, name) in [
        ("boss", "lead"),
        ("lead", "worker"),
        ("boss", "asked"),
        ("gone", "orphaned"),
    ] {
        agents::propose_subordinate(&gateway, &uid(parent), &uid(name), expires)
            .await
            .unwrap();
        if name != "asked" {
            agents::activate(&gateway, &uid(name)).await.unwrap();
        }
    }
    let steward = session(&pool, AS_STEWARD).await;
    agents::retire(&steward, &uid("gone")).await.unwrap();
    run(
        &pool,
        "alter table geekofio.agent disable trigger agent_is_final;
         update geekofio.agent set expires_at = created_at + interval '1 microsecond'
          where uid = 'Geekofio::Agent::\"old\"';
         alter table geekofio.agent enable always trigger agent_is_final",
    )
    .await;

    let out = done(&pool, &["agents"]).await;
    assert_eq!(
        listed(&out),
        [
            "0 boss active",
            "1 lead active",
            "2 worker active",
            "1 asked proposed",
            "0 old expired",
            "0 gone retired",
            "1 orphaned retired",
        ],
        "{out}"
    );
    assert!(out.contains("active, until 2100-01-01 00:00:00 UTC, $0.00\n"));
    assert!(out.contains("retired, until 2100-01-01 00:00:00 UTC, $0.00\n"));

    let status = done(&pool, &["status"]).await;
    let roots = status.split_once("root agents\n").unwrap().1;
    let order = ["boss", "old", "gone"].map(|name| roots.find(name).unwrap());
    assert!(order.is_sorted(), "{status}");
    assert!(!roots.contains("lead"), "{status}");
}

#[sqlx::test(migrations = false)]
async fn an_orchestrator_is_listed_as_one(pool: PgPool) {
    migrate(&pool).await;
    let steward = session(&pool, AS_STEWARD).await;
    agents::create_root(&steward, &uid("boss"), true, SystemTime::now() + DAY)
        .await
        .unwrap();
    let out = done(&pool, &["agents"]).await;
    assert!(out.contains("active, orchestrator, until 2"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn an_agent_cut_off_from_every_root_is_not_trusted(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "alter table geekofio.agent disable trigger all;
         alter table geekofio.agent drop constraint agent_parent_is_registered;
         alter table geekofio.agent alter column kind_id drop not null;
         insert into geekofio.agent (uid, parent_id, depth, expires_at)
         values ('x', 0, 1, now() + interval '1 day')",
    )
    .await;
    untrusted(&pool, &["agents"], "no path to a root").await;
}

/// Creates `boss` under a cap of 300.00.
async fn capped_boss(pool: &PgPool) {
    migrate(pool).await;
    create(pool, "boss").await;
    done(pool, &["cap", "set", "300", "--yes"]).await;
}

const fn allow<'a>(name: &'a str, amount: &'a str) -> [&'a str; 5] {
    ["allowance", "set", name, amount, "--yes"]
}

#[sqlx::test(migrations = false)]
async fn an_allowance_is_set_shown_first_and_may_be_lowered_or_withdrawn(pool: PgPool) {
    capped_boss(&pool).await;

    let before = rows(&pool).await;
    let line = ["allowance", "set", "boss", "0.29"];
    let output = refused(&pool, &line, "add --yes").await;
    assert_eq!(
        output.out,
        "set the monthly allowance of Geekofio::Agent::\"boss\" to $0.29\n\
         allowance before: $0.00\nbalance before: $0.00\n"
    );
    assert_eq!(rows(&pool).await, before);

    let out = done(&pool, &allow("boss", "0.29")).await;
    assert!(out.ends_with("set. balance after: $0.29\n"), "{out}");
    assert!(!out.contains("WITHDRAWS"), "{out}");
    assert!(!out.contains("LOWERS"), "{out}");
    assert_eq!(balance(&pool, "boss").await, 290_000);

    let out = done(&pool, &allow("boss", "300")).await;
    assert!(out.contains("allowance before: $0.29\n"), "{out}");
    assert_eq!(balance(&pool, "boss").await, 300_000_000);

    let out = done(&pool, &allow("boss", "25")).await;
    assert!(out.contains("THIS LOWERS the allowance"), "{out}");
    let out = done(&pool, &allow("boss", "25")).await;
    assert!(!out.contains("THIS LOWERS"), "{out}");

    let out = done(&pool, &allow("boss", "0")).await;
    assert!(out.contains("THIS WITHDRAWS"), "{out}");
    assert_eq!(balance(&pool, "boss").await, 0);
    let funding = ledger::balance(&pool, Account::Funding).await.unwrap();
    assert_eq!(funding, 0);
}

#[sqlx::test(migrations = false)]
async fn a_raise_past_the_cap_or_with_none_is_refused(pool: PgPool) {
    migrate(&pool).await;
    create(&pool, "boss").await;
    let before = rows(&pool).await;
    refused(&pool, &allow("boss", "1"), "no spending cap is set").await;
    assert_eq!(rows(&pool).await, before);

    done(&pool, &["cap", "set", "10", "--yes"]).await;
    let before = rows(&pool).await;
    refused(
        &pool,
        &allow("boss", "10.01"),
        "would pass the month's spending cap",
    )
    .await;
    assert_eq!(rows(&pool).await, before);
    done(&pool, &allow("boss", "10")).await;
}

#[sqlx::test(migrations = false)]
async fn only_an_active_root_with_an_account_gets_an_allowance(pool: PgPool) {
    capped_boss(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    create(&pool, "gone").await;
    // Only the tables' owner can leave an agent without an account.
    let opening = "alter table geekofio.agent disable trigger agent_open_account";
    run(&pool, opening).await;
    create(&pool, "bare").await;
    let opening = "alter table geekofio.agent enable always trigger agent_open_account";
    run(&pool, opening).await;
    let out = done(&pool, &["agents"]).await;
    assert!(out.contains("UTC, no account\n"), "{out}");
    let before = rows(&pool).await;
    refused(&pool, &allow("bare", "1"), "has no ledger account").await;
    refused(&pool, &allow("nobody", "1"), "no agent is registered").await;
    assert_eq!(rows(&pool).await, before);

    agents::propose_subordinate(
        &gateway,
        &uid("boss"),
        &uid("lead"),
        SystemTime::now() + DAY,
    )
    .await
    .unwrap();
    let steward = session(&pool, AS_STEWARD).await;
    agents::retire(&steward, &uid("gone")).await.unwrap();
    let before = rows(&pool).await;
    refused(&pool, &allow("lead", "1"), "not a root agent").await;
    refused(&pool, &allow("gone", "1"), "is retired").await;
    for amount in ["-1", "1.005"] {
        let output = tool(&pool, &allow("boss", amount)).await;
        assert_eq!(output.code, USAGE, "{amount}: {output:?}");
    }
    assert_eq!(rows(&pool).await, before);

    plant(&pool, "ledger_transaction", "raise exception 'broken';").await;
    untrusted(&pool, &allow("boss", "1"), "may or may not have happened").await;
}

#[sqlx::test(migrations = false)]
async fn a_balance_that_cannot_be_read_is_not_taken_for_no_account(pool: PgPool) {
    capped_boss(&pool).await;
    run(
        &pool,
        "revoke select on geekofio.ledger_account from geekofio_steward",
    )
    .await;
    let before = rows(&pool).await;
    for line in [&["agents"][..], &allow("boss", "1")] {
        let output = tool(&pool, line).await;
        assert_eq!(output.code, UNTRUSTED, "{output:?}");
        assert!(!output.out.contains("no account"), "{output:?}");
    }
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn an_allowance_that_cannot_be_read_back_is_still_set(pool: PgPool) {
    capped_boss(&pool).await;
    blind_after(&pool, "ledger_transaction", "ledger_account").await;
    let output = tool(&pool, &allow("boss", "1")).await;
    assert_written_unconfirmed(&output);
    assert!(output.out.ends_with("set.\n"), "{output:?}");
    assert_eq!(balance(&pool, "boss").await, 1_000_000);
}

#[sqlx::test(migrations = false)]
async fn a_busy_read_after_a_write_is_not_called_a_busy_write(pool: PgPool) {
    capped_boss(&pool).await;
    // The balance reads until there is a transfer, and then as a lock kept too long.
    run(
        &pool,
        "create function public.busy() returns boolean language plpgsql as
           $$ begin raise exception using errcode = 'lock_not_available'; end $$;
         alter table geekofio.ledger_account enable row level security;
         create policy stall on geekofio.ledger_account to geekofio_steward using (
             case when exists (select from geekofio.ledger_transaction)
                  then public.busy() else true end)",
    )
    .await;
    let output = tool(&pool, &allow("boss", "1")).await;
    assert_eq!(output.code, DONE, "{output:?}");
    assert!(output.err.starts_with("THE WRITE WAS MADE."), "{output:?}");
    let why = "the balance could not be read: the database is busy";
    assert!(output.err.contains(why), "{output:?}");
    assert!(!output.err.contains("nothing was written"), "{output:?}");
    assert!(!output.err.contains("run it again"), "{output:?}");
    assert_eq!(
        rows(&pool)
            .await
            .iter()
            .filter(|(t, _)| t == "agent_allowance")
            .count(),
        1
    );

    // Ahead of a write it says the same, and nothing more is written.
    let before = rows(&pool).await;
    refused(&pool, &allow("boss", "2"), why).await;
    assert_eq!(rows(&pool).await, before);
}
