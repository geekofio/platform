//! Temporary tables under the registry's names change nothing, and its triggers are pinned.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use agent::*;
use books::*;
use common::any::agents;
use common::{migrate, session};
use sqlx::PgPool;

const SHADOW: &str = "
    create temp table agent (
        id bigint, uid text, parent_id bigint, orchestrator boolean, depth integer,
        created_at timestamptz, expires_at timestamptz);
    insert into pg_temp.agent values
        (1, 'Geekofio::Agent::\"boss\"', null, false, 0, now(), now() + interval '1 day'),
        (90, 'Geekofio::Agent::\"forged\"', null, true, 0, now(), now() + interval '1 day');
    create temp table agent_activation (agent_id bigint);
    create temp table agent_retirement (agent_id bigint);
    insert into pg_temp.agent_retirement values (1), (2), (3)
";

/// Every write and read through the Rust API, with a refusal of each kind still in place.
async fn assert_registry_works(books: &Books, gateway: &PgPool, steward: &PgPool) {
    let (boss, lead) = (uid("boss"), uid("lead"));
    agents::create_root(steward, &boss, true, tomorrow())
        .await
        .unwrap();
    let second = agents::create_root(steward, &uid("two"), true, tomorrow()).await;
    assert!(second.is_err(), "{second:?}");
    let expires = tomorrow() - std::time::Duration::from_secs(60);
    agents::propose_subordinate(gateway, &boss, &lead, expires)
        .await
        .unwrap();
    assert!(agents::chain(gateway, &lead).await.is_err());
    agents::proposal(gateway, &lead).await.unwrap();
    agents::activate(gateway, &lead).await.unwrap();
    let chain = agents::chain(gateway, &lead).await.unwrap();
    assert_eq!(chain.uids(), [boss.clone(), lead.clone()]);
    agents::retire(steward, &boss).await.unwrap();
    assert!(agents::chain(gateway, &lead).await.is_err());
    assert!(
        agents::propose_subordinate(gateway, &lead, &uid("x"), expires)
            .await
            .is_err()
    );
    assert!(agents::chain(&books.owner, &uid("forged")).await.is_err());
}

#[sqlx::test(migrations = false)]
async fn names_planted_in_a_session_change_nothing(pool: PgPool) {
    let books = empty(pool).await;
    let gateway = session(&books.owner, AS_GATEWAY).await;
    let steward = session(&books.owner, AS_STEWARD).await;
    ok(&gateway, SHADOW).await;
    ok(&steward, SHADOW).await;

    assert_registry_works(&books, &gateway, &steward).await;
}

#[sqlx::test(migrations = false)]
async fn the_triggers_are_the_migrators_always_fire_and_pin_their_search_path(pool: PgPool) {
    migrate(&pool).await;

    let functions: Vec<(String, bool, Vec<String>, bool, i64)> = sqlx::query_as(
        "select proname::text, prosecdef, proconfig, proowner = current_user::regrole,
                (select count(*) from aclexplode(coalesce(proacl, acldefault('f', proowner)))
                  where grantee <> proowner)
           from pg_proc where pronamespace = 'geekofio'::regnamespace
            and starts_with(proname::text, 'agent_') order by proname collate \"C\"",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let path = vec!["search_path=pg_catalog, pg_temp".to_owned()];
    let expected = [
        "agent_activation_allowed",
        "agent_allowance_apply",
        "agent_allowance_authorise",
        "agent_allowance_lock",
        "agent_allowance_top",
        "agent_allowance_within_cap",
        "agent_authorise",
        "agent_is_final",
        "agent_kind_action_allowed",
        "agent_kind_approval_allowed",
        "agent_kind_approved",
        "agent_kind_in_use",
        "agent_kind_listed",
        "agent_kind_made",
        "agent_kind_retirement_allowed",
        "agent_kind_within_parent",
        "agent_ledger_account",
        "agent_lock_line",
        "agent_open_account",
        "agent_retire_expired",
        "agent_retirement_allowed",
        "agent_retirement_cascade",
        "agent_send_up",
        "agent_serialise",
    ]
    // Those that write what no role may run as the migrator.
    .map(|name| {
        let definer = [
            "agent_allowance_apply",
            "agent_allowance_top",
            "agent_allowance_within_cap",
            "agent_open_account",
            "agent_retire_expired",
            "agent_retirement_cascade",
        ];
        (
            name.to_owned(),
            definer.contains(&name),
            path.clone(),
            true,
            // The gateway runs the sweep, and it and the steward read the top allowances.
            match name {
                "agent_retire_expired" => 1,
                "agent_allowance_top" => 2,
                _ => 0,
            },
        )
    });
    assert_eq!(functions, expected);

    let triggers: Vec<(String, String, String)> = sqlx::query_as(
        "select c.relname::text, t.tgname::text, t.tgenabled::text
           from pg_trigger t join pg_class c on c.oid = t.tgrelid
          where c.relnamespace = 'geekofio'::regnamespace and not t.tgisinternal
            and starts_with(t.tgname::text, 'agent_')
          order by c.relname collate \"C\", t.tgname collate \"C\"",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut expected: Vec<_> = TRIGGERS.to_vec();
    for name in ["apply", "authorise", "is_final", "lock", "within_cap"] {
        let trigger = format!("agent_allowance_{name}");
        expected.push(("agent_allowance", trigger.leak()));
    }
    expected.push(("ledger_account", "agent_ledger_account"));
    expected.push(("ledger_account", "agent_ledger_account_is_final"));
    expected.extend([
        ("agent_kind", "agent_kind_is_final"),
        ("agent_kind", "agent_kind_listed"),
        ("agent_kind", "agent_kind_made"),
        ("agent_kind_action", "agent_kind_action_allowed"),
        ("agent_kind_action", "agent_kind_is_final"),
        ("agent_kind_approval", "agent_kind_approval_after_stops"),
        ("agent_kind_approval", "agent_kind_approval_allowed"),
        ("agent_kind_approval", "agent_kind_is_final"),
        ("agent_kind_retirement", "agent_kind_is_final"),
        ("agent_kind_retirement", "agent_kind_retirement_allowed"),
        ("agent_kind_retirement", "agent_serialise"),
    ]);
    expected.sort_unstable();
    let expected: Vec<_> = expected
        .into_iter()
        .map(|(table, name)| (table.to_owned(), name.to_owned(), "A".to_owned()))
        .collect();
    assert_eq!(triggers, expected);
}
