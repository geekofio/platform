//! A sum of money reads as dollars wherever the steward decides on it, and a refusal to fund
//! says why.

mod common;

use std::time::SystemTime;

use common::store::approval::{AS_GATEWAY, AS_STEWARD, context, file, publish};
use common::store::{DAY, charter_engine};
use common::*;
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_service::{Call, Config, Gateway, Outcome};
use geekofio_steward::REFUSED;
use geekofio_store::agents;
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
    ledger::fund(&steward, &uid("boss").to_string(), held_by_boss, "")
        .await
        .unwrap();
    let config = Config {
        approval_threshold_micros: 1_000_000,
        approval_wait: DAY,
    };
    let gateway = Gateway::new(charter_engine(), books, config);

    let fund = Call::FundSubordinate {
        agent: "lead".to_owned(),
        amount_micros: 2_500_000_000,
    };
    let create = Call::CreateSubordinate {
        agent: "new".to_owned(),
        expires_at,
        budget_micros: 25_000_001,
    };
    for (call, sum) in [
        (fund, "amountMicros 2500000000 millionths is $2500.00"),
        (create, "budgetMicros 25000001 millionths is $25.000001"),
    ] {
        let id = held(&gateway, call).await;
        let out = done(&pool, &["show", &id]).await;
        let (fields, again) = out.split_once("  again, above the digest:").unwrap();
        let line = format!("  money     | {sum}\n");
        assert!(fields.contains(&line), "{out}");
        assert!(again.contains(&line), "{out}");
        assert_eq!(out.matches("  money     |").count(), 2, "{out}");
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
        out.contains("amountMicros 1 millionths is $0.000001"),
        "{out}"
    );
    assert!(out.contains("withheld until all of it is shown"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn a_receiver_that_may_not_act_is_a_refusal_of_its_own(pool: PgPool) {
    migrate(&pool).await;
    let root = ["agents", "create-root", "boss", "--expires", "2099-01-01"];
    done(&pool, &[&root[..], &["--yes"]].concat()).await;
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

    let output = tool(&pool, &["fund", "boss", "1", "--yes"]).await;

    assert_eq!(output.code, REFUSED, "{output:?}");
    assert_eq!(
        output.err,
        "the receiving agent or one above it is retired, expired or not yet activated\n"
    );
    assert_eq!(rows(&pool).await, before);
}
