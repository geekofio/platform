//! The Rust API, and the readers that refuse rather than guess.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent::*;
use books::*;
use common::any::{self, agents};
use common::{code, session};
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_store::StoreError;
use geekofio_store::agents::{Agent, Chain, MAX_CHAIN};
use sqlx::PgPool;

fn links(chain: &Chain) -> Vec<(EntityUid, bool)> {
    chain
        .agents()
        .iter()
        .map(|agent| (agent.uid.clone(), agent.orchestrator))
        .collect()
}

macro_rules! refuses {
    ($result:expr, $pattern:pat) => {{
        let result = $result;
        assert!(matches!(result, Err($pattern)), "{result:?}");
    }};
}

macro_rules! names {
    ($result:expr, $variant:ident, $name:expr) => {{
        match $result {
            Err(StoreError::$variant(named)) => assert_eq!(named, text($name)),
            other => panic!("{other:?}"),
        }
    }};
}

#[sqlx::test(migrations = false)]
async fn a_chain_runs_from_the_root_down_with_each_flag(pool: PgPool) {
    let books = org(pool).await;

    for role in [&books.gateway, &books.steward] {
        let chain = agents::chain(role, &uid("worker")).await.unwrap();
        assert_eq!(
            links(&chain),
            [
                (uid("boss"), true),
                (uid("lead"), false),
                (uid("worker"), false)
            ]
        );
        assert_eq!(chain.uids(), [uid("boss"), uid("lead"), uid("worker")]);
    }
    let root = agents::chain(&books.gateway, &uid("other")).await.unwrap();
    assert_eq!(
        root.agents(),
        [Agent {
            uid: uid("other"),
            orchestrator: false,
            kind: any::kind(),
        }]
    );
}

#[sqlx::test(migrations = false)]
async fn a_subordinate_acts_only_once_activated_and_until_retired(pool: PgPool) {
    let books = org(pool).await;
    let (gateway, new, lead) = (&books.gateway, uid("new"), uid("lead"));

    names!(agents::chain(gateway, &new).await, AgentUnknown, "new");
    agents::propose_subordinate(gateway, &lead, &new, tomorrow() - Duration::from_secs(60))
        .await
        .unwrap();
    names!(agents::chain(gateway, &new).await, AgentProposed, "new");
    let proposal = agents::proposal(gateway, &new).await.unwrap();

    agents::activate(gateway, &new).await.unwrap();
    let chain = agents::chain(gateway, &new).await.unwrap();
    assert_eq!(chain.uids(), [uid("boss"), lead.clone(), new.clone()]);
    assert_eq!(chain.entities().unwrap(), proposal.entities().unwrap());
    names!(
        agents::proposal(gateway, &new).await,
        AgentNotProposed,
        "new"
    );
    names!(
        agents::proposal(gateway, &uid("other")).await,
        AgentNotProposed,
        "other"
    );

    agents::retire(gateway, &new).await.unwrap();
    names!(agents::chain(gateway, &new).await, AgentRetired, "new");
    names!(agents::proposal(gateway, &new).await, AgentRetired, "new");
}

#[sqlx::test(migrations = false)]
async fn a_retired_or_proposed_ancestor_stops_everyone_below(pool: PgPool) {
    let books = org(pool).await;
    let (gateway, worker) = (&books.gateway, uid("worker"));
    ok(gateway, child("pending", "worker")).await;

    tamper(
        &books.owner,
        &format!(
            "delete from geekofio.agent_activation where agent_id = {}",
            agent_id("lead")
        ),
    )
    .await;
    names!(agents::chain(gateway, &worker).await, AgentProposed, "lead");
    names!(
        agents::proposal(gateway, &uid("pending")).await,
        AgentProposed,
        "lead"
    );
    ok(&books.owner, activation("lead")).await;
    agents::chain(gateway, &worker).await.unwrap();
    agents::proposal(gateway, &uid("pending")).await.unwrap();

    agents::retire(gateway, &uid("lead")).await.unwrap();
    names!(agents::chain(gateway, &worker).await, AgentRetired, "lead");
    names!(
        agents::proposal(gateway, &uid("pending")).await,
        AgentRetired,
        "lead"
    );
    agents::chain(gateway, &uid("peer")).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn expiry_is_judged_by_the_databases_clock(pool: PgPool) {
    let books = org(pool).await;
    let (gateway, boss, worker) = (&books.gateway, uid("boss"), uid("worker"));
    join(gateway, "worker", "brief").await;
    agents::chain(gateway, &uid("brief")).await.unwrap();
    expire(&books.owner, "brief").await;
    names!(
        agents::chain(gateway, &uid("brief")).await,
        AgentExpired,
        "brief"
    );
    agents::chain(gateway, &worker).await.unwrap();

    // An ancestor that expired alone, which the triggers never write.
    expire(&books.owner, "boss").await;
    names!(agents::chain(gateway, &worker).await, AgentExpired, "boss");
    names!(agents::chain(gateway, &boss).await, AgentExpired, "boss");
}

#[sqlx::test(migrations = false)]
async fn a_chain_is_valid_until_the_first_expiry_in_it(pool: PgPool) {
    let books = empty(pool).await;
    let (gateway, boss, sub) = (&books.gateway, uid("boss"), uid("sub"));
    let micros = |time: SystemTime| {
        let micros = time.duration_since(UNIX_EPOCH).unwrap().as_micros();
        UNIX_EPOCH + Duration::from_micros(micros.try_into().unwrap())
    };
    let long = micros(tomorrow());
    let short = long - Duration::from_secs(3600);
    agents::create_root(&books.steward, &boss, false, long)
        .await
        .unwrap();
    agents::propose_subordinate(gateway, &boss, &sub, short)
        .await
        .unwrap();
    let now = || async {
        let now: i64 =
            sqlx::query_scalar("select (extract(epoch from clock_timestamp()) * 1000000)::int8")
                .fetch_one(&books.owner)
                .await
                .unwrap();
        UNIX_EPOCH + Duration::from_micros(now.try_into().unwrap())
    };

    let proposal = agents::proposal(gateway, &sub).await.unwrap();
    assert_eq!(proposal.valid_until(), short);
    agents::activate(gateway, &sub).await.unwrap();
    let before = now().await;
    let chain = agents::chain(gateway, &sub).await.unwrap();
    let after = now().await;
    assert_eq!(chain.valid_until(), short);
    assert!((before..=after).contains(&chain.read_at()));
    let root = agents::chain(gateway, &boss).await.unwrap();
    assert_eq!(root.valid_until(), long);

    // An ancestor that expires first, which the triggers never write.
    let sooner = format!(
        "update geekofio.agent set expires_at = expires_at - interval '2 hours' where id = {}",
        agent_id("boss")
    );
    tamper(&books.owner, &sooner).await;
    let chain = agents::chain(gateway, &sub).await.unwrap();
    assert_eq!(chain.valid_until(), long - Duration::from_secs(7200));
}

#[sqlx::test(migrations = false)]
async fn a_chain_past_the_limit_is_refused(pool: PgPool) {
    let books = empty(pool).await;
    ok(
        &books.steward,
        root("0", false, "now() + interval '1 hour'"),
    )
    .await;
    for depth in 1..MAX_CHAIN {
        join(&books.gateway, &(depth - 1).to_string(), &depth.to_string()).await;
    }
    let deepest = uid(&(MAX_CHAIN - 1).to_string());
    let chain = agents::chain(&books.gateway, &deepest).await.unwrap();
    assert_eq!(chain.agents().len(), MAX_CHAIN);

    tamper(
        &books.owner,
        &format!(
            "alter table geekofio.agent drop constraint agent_depth_bounded;
             insert into geekofio.agent (uid, parent_id, depth, expires_at, kind_id)
             select '{}', id, 8, expires_at, kind_id from geekofio.agent where uid = '{}';
             insert into geekofio.agent_activation (agent_id) values ({})",
            text("8"),
            text("7"),
            agent_id("8")
        ),
    )
    .await;
    refuses!(
        agents::chain(&books.gateway, &uid("8")).await,
        StoreError::AgentTooDeep
    );
}

#[sqlx::test(migrations = false)]
async fn a_damaged_registry_is_refused_and_not_guessed_at(pool: PgPool) {
    let books = org(pool).await;
    let (gateway, worker) = (&books.gateway, uid("worker"));

    let set = |change: &str, name: &str| {
        format!(
            "update geekofio.agent set {change} where uid = '{}'",
            text(name)
        )
    };
    // A cycle ends at the depth bound.
    tamper(
        &books.owner,
        &format!(
            "alter table geekofio.agent drop constraint agent_parent_is_older;
             alter table geekofio.agent drop constraint agent_only_a_root_is_at_depth_0;
             alter table geekofio.agent drop constraint agent_orchestrator_is_a_root;
             {}",
            set(&format!("parent_id = {}", agent_id("worker")), "boss")
        ),
    )
    .await;
    refuses!(
        agents::chain(gateway, &worker).await,
        StoreError::AgentTooDeep
    );

    tamper(
        &books.owner,
        &format!(
            "alter table geekofio.agent drop constraint agent_parent_is_registered;
             {}",
            set("parent_id = 999", "boss")
        ),
    )
    .await;
    names!(agents::chain(gateway, &worker).await, AgentOrphan, "worker");

    tamper(&books.owner, &set("parent_id = null", "boss")).await;
    agents::chain(gateway, &worker).await.unwrap();

    tamper(
        &books.owner,
        &format!(
            "alter table geekofio.agent alter column orchestrator drop not null;
             {}",
            set("orchestrator = null", "boss")
        ),
    )
    .await;
    refuses!(
        agents::chain(gateway, &worker).await,
        StoreError::Database(sqlx::Error::ColumnDecode { .. })
    );
}

#[sqlx::test(migrations = false)]
async fn only_the_canonical_spelling_of_an_agent_is_read(pool: PgPool) {
    let books = org(pool).await;
    for spelling in [
        r#"Geekofio :: Agent :: "lead""#,
        r#"Geekofio::Finding::"lead""#,
        "lead",
    ] {
        tamper(
            &books.owner,
            &format!(
                "update geekofio.agent set uid = '{spelling}'
                  where id = (select parent_id from geekofio.agent where uid = '{}')",
                text("worker")
            ),
        )
        .await;
        match agents::chain(&books.gateway, &uid("worker")).await {
            Err(StoreError::AgentUid(named)) => assert_eq!(named, spelling),
            other => panic!("{other:?}"),
        }
    }
}

#[sqlx::test(migrations = false)]
async fn an_unusual_id_reads_back_as_itself(pool: PgPool) {
    let books = empty(pool).await;
    let odd: EntityUid = geekofio_gateway::cedar_policy::EntityUid::from_type_name_and_id(
        "Geekofio::Agent".parse().unwrap(),
        geekofio_gateway::cedar_policy::EntityId::new("a \"b\" \\ \n \0 é '"),
    );
    agents::create_root(&books.steward, &odd, false, tomorrow())
        .await
        .unwrap();

    let chain = agents::chain(&books.gateway, &odd).await.unwrap();
    assert_eq!(chain.uids(), [odd]);
}

#[sqlx::test(migrations = false)]
async fn a_write_that_names_no_agent_is_an_error(pool: PgPool) {
    let books = org(pool).await;
    let (gateway, ghost) = (&books.gateway, uid("ghost"));
    let finding: EntityUid = r#"Geekofio::Finding::"f""#.parse().unwrap();

    names!(
        agents::propose_subordinate(gateway, &ghost, &uid("x"), tomorrow()).await,
        AgentUnknown,
        "ghost"
    );
    names!(
        agents::activate(gateway, &ghost).await,
        AgentUnknown,
        "ghost"
    );
    names!(agents::retire(gateway, &ghost).await, AgentUnknown, "ghost");
    for result in [
        agents::create_root(&books.steward, &finding, false, tomorrow()).await,
        agents::propose_subordinate(gateway, &uid("lead"), &finding, tomorrow()).await,
        agents::propose_subordinate(gateway, &finding, &uid("x"), tomorrow()).await,
        agents::activate(gateway, &finding).await,
        agents::retire(gateway, &finding).await,
        agents::chain(gateway, &finding).await.map(drop),
        agents::proposal(gateway, &finding).await.map(drop),
    ] {
        refuses!(result, StoreError::AgentUid(_));
    }
    let before_1970 = UNIX_EPOCH - Duration::from_secs(1);
    refuses!(
        agents::create_root(&books.steward, &uid("x"), false, before_1970).await,
        StoreError::Period
    );
}

#[sqlx::test(migrations = false)]
async fn a_write_that_breaks_a_rule_names_it(pool: PgPool) {
    let books = org(pool).await;
    let (gateway, steward) = (&books.gateway, &books.steward);
    let (lead, new) = (uid("lead"), uid("new"));
    let hour = Duration::from_secs(3600);
    let soon = tomorrow() - hour;
    let past = UNIX_EPOCH + hour;

    names!(
        agents::create_root(steward, &lead, false, soon).await,
        AgentTaken,
        "lead"
    );
    names!(
        agents::propose_subordinate(gateway, &uid("peer"), &lead, soon).await,
        AgentTaken,
        "lead"
    );
    refuses!(
        agents::create_root(steward, &new, true, soon).await,
        StoreError::AgentSecondOrchestrator
    );
    names!(
        agents::create_root(steward, &new, false, past).await,
        AgentExpired,
        "new"
    );
    refuses!(
        agents::create_root(steward, &uid(&"x".repeat(256)), false, soon).await,
        StoreError::AgentUid(_)
    );
    names!(
        agents::propose_subordinate(gateway, &lead, &new, tomorrow() + hour).await,
        AgentOutlivesParent,
        "new"
    );
    agents::propose_subordinate(gateway, &lead, &new, soon)
        .await
        .unwrap();
    names!(
        agents::propose_subordinate(gateway, &new, &uid("x"), soon).await,
        AgentParentInactive,
        "new"
    );
    agents::activate(gateway, &new).await.unwrap();
    names!(
        agents::activate(gateway, &new).await,
        AgentNotProposed,
        "new"
    );
    agents::retire(gateway, &new).await.unwrap();
    names!(
        agents::activate(gateway, &new).await,
        AgentNotProposed,
        "new"
    );
    names!(agents::retire(gateway, &new).await, AgentRetired, "new");
    // A rule the API does not name stays a database error.
    refuses!(
        agents::create_root(gateway, &uid("y"), false, soon).await,
        StoreError::Database(_)
    );
}

#[sqlx::test(migrations = false)]
async fn a_subordinate_past_the_limit_is_named_as_too_deep(pool: PgPool) {
    let books = empty(pool).await;
    ok(
        &books.steward,
        root("0", false, "now() + interval '1 hour'"),
    )
    .await;
    for depth in 1..MAX_CHAIN {
        join(&books.gateway, &(depth - 1).to_string(), &depth.to_string()).await;
    }
    let deepest = uid(&(MAX_CHAIN - 1).to_string());
    let soon = UNIX_EPOCH.elapsed().unwrap() + Duration::from_secs(60);
    refuses!(
        agents::propose_subordinate(&books.gateway, &deepest, &uid("x"), UNIX_EPOCH + soon).await,
        StoreError::AgentTooDeep
    );
}

#[sqlx::test(migrations = false)]
async fn a_reader_with_no_tables_or_no_grant_gets_an_error(pool: PgPool) {
    let state = |result: Result<Chain, StoreError>| match result {
        Err(StoreError::Database(error)) => code(&error),
        other => panic!("{other:?}"),
    };
    // undefined_table
    assert_eq!(
        state(agents::chain(&pool, &uid("a")).await).as_deref(),
        Some("42P01")
    );
    let books = org(pool).await;
    let stranger = session(&books.owner, "set role pg_monitor").await;
    assert_eq!(
        state(agents::chain(&stranger, &uid("lead")).await).as_deref(),
        Some(PERMISSION_DENIED)
    );
}

#[sqlx::test(migrations = false)]
async fn a_lineage_names_the_whole_line_whatever_its_state(pool: PgPool) {
    let books = org(pool).await;
    let gateway = &books.gateway;
    let line = ["boss", "lead", "worker", "new"].map(uid);
    let new = &line[3];

    names!(agents::lineage(gateway, new).await, AgentUnknown, "new");
    let expires = tomorrow() - Duration::from_secs(60);
    agents::propose_subordinate(gateway, &line[2], new, expires)
        .await
        .unwrap();
    assert_eq!(agents::lineage(gateway, new).await.unwrap(), line);
    let proposal = agents::proposal(gateway, new).await.unwrap();
    assert_eq!(proposal.uids(), line);

    agents::retire(gateway, &line[1]).await.unwrap();
    refuses!(
        agents::chain(gateway, new).await,
        StoreError::AgentRetired(_)
    );
    assert_eq!(agents::lineage(gateway, new).await.unwrap(), line);

    let elsewhere: EntityUid = r#"Geekofio::Finding::"f""#.parse().unwrap();
    refuses!(
        agents::lineage(gateway, &elsewhere).await,
        StoreError::AgentUid(_)
    );
}

#[sqlx::test(migrations = false)]
async fn a_registered_line_reads_whatever_state_its_agents_are_in(pool: PgPool) {
    let books = org(pool).await;
    let gateway = &books.gateway;
    ok(gateway, child("pending", "worker")).await;
    agents::retire(gateway, &uid("lead")).await.unwrap();

    let line = agents::registered(gateway, &uid("pending")).await.unwrap();

    let read: Vec<_> = line.iter().map(|agent| agent.uid.clone()).collect();
    assert_eq!(read, ["boss", "lead", "worker", "pending"].map(uid));
    let flags: Vec<_> = line.iter().map(|agent| agent.orchestrator).collect();
    assert_eq!(flags, [true, false, false, false]);
    assert!(line.iter().all(|agent| agent.kind == any::kind()));
    let unknown = agents::registered(gateway, &uid("nobody")).await.unwrap();
    assert!(unknown.is_empty());
}
