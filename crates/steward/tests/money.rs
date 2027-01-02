//! A sum of money reads as dollars wherever the steward decides on it, and a refusal to fund
//! says why.

mod common;

use std::time::SystemTime;

use common::store::DAY;
use common::store::any::{self, agents};
use common::store::approval::{AS_GATEWAY, AS_STEWARD, context, file, publish};
use common::*;
use geekofio_gateway::PolicyFiles;
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_service::{Call, Config, Gateway, Outcome};
use geekofio_steward::{DONE, REFUSED, Setup};
use geekofio_store::charter::{self, Release};
use geekofio_store::ledger::{self, Micros};
use serde_json::json;
use sqlx::PgPool;

fn uid(name: &str) -> EntityUid {
    format!(r#"Geekofio::Agent::"{name}""#).parse().unwrap()
}

/// What the gateway's own service files for a call above its threshold.
async fn held(gateway: &Gateway, call: Call) -> String {
    match gateway.call(&uid("boss"), call).await.unwrap() {
        Outcome::Held(id) => id.0.to_string(),
        other => panic!("not held: {other:?}"),
    }
}

#[sqlx::test(migrations = false)]
async fn a_filed_sum_is_shown_in_dollars_beside_the_digest(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    let books = session(&pool, AS_GATEWAY).await;
    agents::create_root(&steward, &uid("boss"), true, SystemTime::now() + DAY * 2)
        .await
        .unwrap();
    let expires_at = SystemTime::now() + DAY;
    agents::propose_subordinate(&books, &uid("boss"), &uid("lead"), expires_at)
        .await
        .unwrap();
    agents::activate(&books, &uid("lead")).await.unwrap();
    let held_by_boss = Micros::new(9_000_000_000).unwrap();
    ledger::fund(&pool, &uid("boss").to_string(), held_by_boss, "", None)
        .await
        .unwrap();
    let config = Config {
        approval_threshold_micros: 1_000_000,
        approval_wait: DAY,
        key_connections: 8,
    };
    let release = Release {
        version: "v1.0.0".to_owned(),
        commit: [1; 20],
        policies: PolicyFiles::CARRIED.sha256(),
    };
    charter::adopt(&steward, &release).await.unwrap();
    let gateway = Gateway::new(PolicyFiles::CARRIED, books, config).unwrap();

    let fund = Call::FundSubordinate {
        agent: "lead".to_owned(),
        amount_micros: 2_500_000_000,
    };
    let create = Call::CreateSubordinate {
        agent: "new".to_owned(),
        expires_at,
        budget_micros: 25_000_001,
        kind: any::kind(),
    };
    for (call, sum, monthly) in [
        (
            fund,
            "$2500.00 is amountMicros 2500000000 millionths",
            "$2500.00 a month is allowanceAfterMicros 2500000000 millionths",
        ),
        (
            create,
            "$25.000001 is budgetMicros 25000001 millionths",
            "$25.000001 a month is allowanceAfterMicros 25000001 millionths",
        ),
    ] {
        let id = held(&gateway, call).await;
        // A kind of every action is longer than what is shown unasked.
        let out = done(&pool, &["show", &id, "--full"]).await;
        let (fields, again) = out.split_once("  again, above the digest:").unwrap();
        let line = format!("  money     | {sum}\n");
        assert!(fields.contains(&line), "{out}");
        assert!(again.contains(&line), "{out}");
        let line = format!("  money     | {monthly}\n");
        assert!(fields.contains(&line), "{out}");
        assert!(again.contains(&line), "{out}");
        assert_eq!(out.matches("  money     |").count(), 4, "{out}");
        let digest = value(&out, "  digest    ");
        done(&pool, &["approve", &id, "--digest", digest, "--yes"]).await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_sum_under_a_context_that_is_cut_does_not_bring_the_digest_back(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let mut action = publish();
    action.context = context(json!({ "amountMicros": 1, "note": "x".repeat(2000) }));
    let id = file(&gateway, &action).await.0.to_string();

    let out = done(&pool, &["show", &id]).await;

    assert!(
        out.contains("$0.000001 is amountMicros 1 millionths"),
        "{out}"
    );
    assert!(out.contains("withheld until all of it is shown"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn the_narrowest_terminal_never_splits_the_dollar_figure(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let mut action = publish();
    action.context = context(json!({ "amountMicros": i64::MAX }));
    let id = file(&gateway, &action).await.0.to_string();
    let narrowest = Setup {
        columns: Some(40),
        ..Setup::default()
    };

    let output = tool_setup(narrowest, &pool, &["show", &id]).await;

    assert_eq!(output.code, DONE, "{output:?}");
    let whole = "  money     | $9223372036854.775807 ";
    assert_eq!(output.out.matches(whole).count(), 2, "{}", output.out);
}

#[sqlx::test(migrations = false)]
async fn a_receiver_that_may_not_act_is_a_refusal_of_its_own(pool: PgPool) {
    migrate(&pool).await;
    let root = [
        "agents",
        "create-root",
        "boss",
        "--expires",
        "2099-01-01",
        "--kind=reader",
        "--actions=readTask",
    ];
    done(&pool, &[&root[..], &["--yes"]].concat()).await;
    done(&pool, &["cap", "set", "300", "--yes"]).await;
    // A retirement that lands between the tool's look at the agent and its transfer. The
    // trigger's name sorts ahead of the ledger's own.
    run(
        &pool,
        "create function public.retire_all() returns trigger
           language plpgsql security definer as $$
           begin
             insert into geekofio.agent_retirement (agent_id) select id from geekofio.agent;
             return new;
           end $$;
         create trigger aaa before insert on geekofio.ledger_transaction
           for each row execute function public.retire_all()",
    )
    .await;
    let before = rows(&pool).await;

    let output = tool(&pool, &["allowance", "set", "boss", "1", "--yes"]).await;

    assert_eq!(output.code, REFUSED, "{output:?}");
    assert_eq!(
        output.err,
        "the receiving agent or one above it is retired, expired or not yet activated\n"
    );
    assert_eq!(rows(&pool).await, before);
}
