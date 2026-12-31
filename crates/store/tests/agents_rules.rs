//! What the database refuses to put in the registry, attacked with raw SQL.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use agent::*;
use books::*;
use common::any::ID as ANY;
use common::session;
use sqlx::PgPool;

const RESTRICT_VIOLATION: &str = "23001";
const NOT_SUPPORTED: &str = "0A000";
const TABLES: [&str; 3] = ["agent", "agent_activation", "agent_retirement"];

const IN_AN_HOUR: &str = "now() + interval '1 hour'";

async fn count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.agent")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn next_id(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select last_value + 1 from geekofio.agent_id_seq")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn inactive(pool: &PgPool, sql: String) {
    refused(pool, sql, CHECK_VIOLATION, Some("agent_parent_is_active")).await;
}

async fn unactivatable(pool: &PgPool, sql: String) {
    let constraint = Some("agent_activation_of_a_proposal");
    refused(pool, sql, CHECK_VIOLATION, constraint).await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_cannot_be_its_own_ancestor(pool: PgPool) {
    let books = org(pool).await;
    let next = next_id(&books.owner).await;
    let own = child_of_id("x", &(next + 1).to_string());
    let pair = |first: i64| {
        format!(
            "insert into geekofio.agent (uid, parent_id, depth, expires_at, kind_id)
             values ('x', {}, 1, {IN_AN_HOUR}, {ANY}), ('y', {first}, 1, {IN_AN_HOUR}, {ANY})",
            first + 1
        )
    };

    inactive(&books.gateway, child_of_id("x", &next.to_string())).await;
    inactive(&books.gateway, own).await;
    // The constraint stands behind the triggers.
    ok(
        &books.owner,
        "alter table geekofio.agent disable trigger agent_authorise;
         alter table geekofio.agent disable trigger agent_kind_within_parent",
    )
    .await;
    let older = Some("agent_parent_is_older");
    let next = next_id(&books.owner).await;
    let own = format!(
        "insert into geekofio.agent (uid, parent_id, depth, expires_at, kind_id)
         values ('x', {}, 1, {IN_AN_HOUR}, {ANY})",
        next
    );
    refused(&books.owner, own, CHECK_VIOLATION, older).await;
    let cycle = pair(next_id(&books.owner).await + 1);
    refused(&books.owner, cycle, CHECK_VIOLATION, older).await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_cannot_outlive_its_parent(pool: PgPool) {
    let books = org(pool).await;
    let longer = child_after("x", "lead", "'1 microsecond'");
    let within = Some("agent_expires_within_parent");

    refused(&books.gateway, longer, CHECK_VIOLATION, within).await;
    ok(&books.gateway, child("x", "lead")).await;
    ok(&books.gateway, child_after("y", "lead", "'-1 second'")).await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_has_a_finite_future_expiry_and_a_bounded_uid(pool: PgPool) {
    let books = empty(pool).await;
    for (expires, constraint) in [
        ("now()", "agent_expires_after_creation"),
        ("now() - interval '1 day'", "agent_expires_after_creation"),
        ("'infinity'", "agent_expires_at_finite"),
    ] {
        let sql = root("x", false, expires);
        refused(&books.steward, sql, CHECK_VIOLATION, Some(constraint)).await;
    }
    refused(
        &books.steward,
        root("x", false, "null"),
        NOT_NULL_VIOLATION,
        None,
    )
    .await;

    let named = |uid: String| {
        format!(
            "insert into geekofio.agent (uid, expires_at, kind_id)
             values ({uid}, {IN_AN_HOUR}, {ANY})"
        )
    };
    for uid in ["''", "repeat('x', 257)"] {
        let length = Some("agent_uid_length");
        refused(
            &books.steward,
            named(uid.to_owned()),
            CHECK_VIOLATION,
            length,
        )
        .await;
    }
    ok(&books.steward, named("repeat('x', 256)".to_owned())).await;
    let twice = named("repeat('x', 256)".to_owned());
    refused(
        &books.steward,
        twice,
        UNIQUE_VIOLATION,
        Some("agent_uid_once"),
    )
    .await;
}

#[sqlx::test(migrations = false)]
async fn there_is_at_most_one_orchestrator(pool: PgPool) {
    let books = org(pool).await;
    let one = Some("agent_one_orchestrator");
    let second = root("x", true, IN_AN_HOUR);

    refused(&books.steward, second.clone(), UNIQUE_VIOLATION, one).await;
    ok(&books.steward, root("x", false, IN_AN_HOUR)).await;
    ok(&books.gateway, retirement("boss")).await;
    let pair = format!(
        "insert into geekofio.agent (uid, orchestrator, expires_at, kind_id)
         values ('a', true, {IN_AN_HOUR}, {ANY}), ('b', true, {IN_AN_HOUR}, {ANY})"
    );
    refused(&books.steward, pair, UNIQUE_VIOLATION, one).await;
    ok(&books.steward, root("y", true, IN_AN_HOUR)).await;
    refused(
        &books.steward,
        root("z", true, IN_AN_HOUR),
        UNIQUE_VIOLATION,
        one,
    )
    .await;

    // An expired orchestrator can act no more, so it can be replaced.
    expire(&books.owner, "y").await;
    ok(&books.steward, root("z", true, IN_AN_HOUR)).await;
}

#[sqlx::test(migrations = false)]
async fn the_orchestrator_is_a_root(pool: PgPool) {
    let books = org(pool).await;
    ok(&books.gateway, retirement("boss")).await;
    let under = format!(
        "insert into geekofio.agent (uid, parent_id, orchestrator, expires_at, kind_id)
         values ('x', {}, true, {IN_AN_HOUR}, {ANY})",
        agent_id("other")
    );

    denied(&books.gateway, under.clone()).await;
    denied(&books.steward, under.clone()).await;
    let root_only = Some("agent_orchestrator_is_a_root");
    refused(&books.owner, under, CHECK_VIOLATION, root_only).await;
}

#[sqlx::test(migrations = false)]
async fn each_role_registers_only_its_own_kind_of_agent(pool: PgPool) {
    let books = org(pool).await;
    let before = count(&books.owner).await;

    denied(&books.gateway, root("x", false, IN_AN_HOUR)).await;
    let null_parent = child_of_id("x", "null");
    denied(&books.gateway, null_parent).await;
    denied(&books.steward, child("x", "lead")).await;
    // With the columns granted too, the trigger still tells the roles apart.
    ok(
        &books.owner,
        "grant insert on geekofio.agent to geekofio_gateway, geekofio_steward",
    )
    .await;
    denied(&books.gateway, root("x", false, IN_AN_HOUR)).await;
    denied(&books.steward, child("x", "lead")).await;
    for name in ["activate", "retire"] {
        let sql = match name {
            "activate" => activation("lead"),
            _ => retirement("lead"),
        };
        denied(&books.steward, sql).await;
    }
    assert_eq!(count(&books.owner).await, before);

    ok(&books.steward, root("x", false, IN_AN_HOUR)).await;
    ok(&books.gateway, child("y", "lead")).await;
    ok(&books.gateway, activation("y")).await;
    ok(&books.gateway, retirement("y")).await;
}

#[sqlx::test(migrations = false)]
async fn neither_role_chooses_an_id_a_depth_or_a_time(pool: PgPool) {
    let books = org(pool).await;
    for role in [&books.gateway, &books.steward] {
        for (column, value) in [("id", "99"), ("depth", "0"), ("created_at", "now()")] {
            let sql = format!(
                "insert into geekofio.agent ({column}, uid, expires_at)
                 overriding system value values ({value}, 'x', {IN_AN_HOUR})"
            );
            denied(role, sql).await;
        }
        for (table, column) in [
            ("agent_activation", "activated_at"),
            ("agent_retirement", "retired_at"),
        ] {
            let sql = format!(
                "insert into geekofio.{table} (agent_id, {column}) values ({}, now())",
                agent_id("lead")
            );
            denied(role, sql).await;
        }
        denied(role, "select setval('geekofio.agent_id_seq', 1)").await;
    }
}

#[sqlx::test(migrations = false)]
async fn nothing_is_registered_under_a_parent_that_cannot_act(pool: PgPool) {
    let books = org(pool).await;
    let gateway = &books.gateway;
    ok(gateway, child("proposed", "lead")).await;

    inactive(gateway, child("x", "proposed")).await;
    inactive(gateway, child_of_id("x", "999")).await;
    ok(gateway, child("x", "worker")).await;

    // A retired parent, then a retired ancestor above a parent that is not.
    ok(gateway, retirement("lead")).await;
    inactive(gateway, child("y", "lead")).await;
    inactive(gateway, child("y", "worker")).await;
    ok(gateway, child("y", "peer")).await;

    ok(&books.steward, root("brief", false, IN_AN_HOUR)).await;
    ok(gateway, child("early", "brief")).await;
    expire(&books.owner, "brief").await;
    inactive(gateway, child_of_id("z", &agent_id("brief"))).await;
}

#[sqlx::test(migrations = false)]
async fn the_whole_line_above_a_parent_is_checked(pool: PgPool) {
    let books = org(pool).await;
    ok(&books.gateway, child("pending", "worker")).await;
    let expire = |after: &str| {
        format!(
            "update geekofio.agent set expires_at = created_at + interval '{after}'
              where id = {}",
            agent_id("boss")
        )
    };
    let unmake = format!(
        "delete from geekofio.agent_activation where agent_id = {}",
        agent_id("lead")
    );

    // Neither state can be written through the triggers.
    for (change, undo) in [
        (expire("1 microsecond"), expire("1 day")),
        (unmake, activation("lead")),
    ] {
        tamper(&books.owner, &change).await;
        inactive(&books.gateway, child_of_id("x", &agent_id("worker"))).await;
        unactivatable(&books.gateway, activation("pending")).await;
        tamper(&books.owner, &undo).await;
    }
    ok(&books.gateway, child("x", "worker")).await;
    ok(&books.gateway, activation("pending")).await;
}

#[sqlx::test(migrations = false)]
async fn a_line_that_reaches_no_root_takes_nothing(pool: PgPool) {
    let books = org(pool).await;
    ok(&books.gateway, child("pending", "worker")).await;
    // A walk that did not end would be cancelled here rather than refused.
    let gateway = session(
        &books.owner,
        "set role geekofio_gateway; set statement_timeout = '10s'",
    )
    .await;
    tamper(
        &books.owner,
        "alter table geekofio.agent drop constraint agent_parent_is_registered;
         alter table geekofio.agent drop constraint agent_parent_is_older",
    )
    .await;

    // A parent that is not there, then a cycle.
    for parent in ["0".to_owned(), agent_id("worker")] {
        let change = format!(
            "update geekofio.agent set parent_id = {parent} where id = {}",
            agent_id("lead")
        );
        tamper(&books.owner, &change).await;
        inactive(&gateway, child_of_id("x", &agent_id("worker"))).await;
        unactivatable(&gateway, activation("pending")).await;
    }
}

#[sqlx::test(migrations = false)]
async fn only_a_root_is_at_depth_0(pool: PgPool) {
    let books = org(pool).await;
    // The trigger sets the depth, and the constraint stands behind it.
    ok(
        &books.owner,
        "alter table geekofio.agent disable trigger agent_authorise;
         alter table geekofio.agent disable trigger agent_kind_within_parent",
    )
    .await;
    let row = |name: &str, parent: &str, depth: i32| {
        format!(
            "insert into geekofio.agent (uid, parent_id, depth, expires_at, kind_id)
             values ('{name}', {parent}, {depth}, {IN_AN_HOUR}, {ANY})"
        )
    };
    let rule = Some("agent_only_a_root_is_at_depth_0");
    for sql in [row("x", &agent_id("boss"), 0), row("x", "null", 1)] {
        refused(&books.owner, sql, CHECK_VIOLATION, rule).await;
    }
    ok(&books.owner, row("x", &agent_id("boss"), 1)).await;
    ok(&books.owner, row("y", "null", 0)).await;
}

#[sqlx::test(migrations = false)]
async fn only_a_live_proposal_is_activated(pool: PgPool) {
    let books = org(pool).await;
    let gateway = &books.gateway;
    let twice = Some("agent_activation_once");

    unactivatable(gateway, activation("boss")).await;
    unactivatable(
        gateway,
        "insert into geekofio.agent_activation (agent_id) values (999)".to_owned(),
    )
    .await;
    refused(gateway, activation("lead"), UNIQUE_VIOLATION, twice).await;

    ok(gateway, child("retired", "lead")).await;
    ok(gateway, retirement("retired")).await;
    unactivatable(gateway, activation("retired")).await;

    ok(gateway, child_after("brief", "lead", "'0'")).await;
    ok(gateway, child("orphaned", "peer")).await;
    ok(gateway, retirement("peer")).await;
    unactivatable(gateway, activation("orphaned")).await;

    ok(gateway, child("soon", "lead")).await;
    expire(&books.owner, "soon").await;
    unactivatable(gateway, activation("soon")).await;
    ok(gateway, activation("brief")).await;
}

#[sqlx::test(migrations = false)]
async fn a_retirement_is_for_good(pool: PgPool) {
    let books = org(pool).await;
    let gateway = &books.gateway;
    ok(gateway, retirement("lead")).await;

    let once = Some("agent_retirement_once");
    refused(gateway, retirement("lead"), UNIQUE_VIOLATION, once).await;
    let activated = Some("agent_activation_of_a_proposal");
    refused(gateway, activation("lead"), CHECK_VIOLATION, activated).await;
    let delete = "delete from geekofio.agent_retirement";
    denied(gateway, delete).await;
    refused(&books.owner, delete, RESTRICT_VIOLATION, None).await;
}

#[sqlx::test(migrations = false)]
async fn no_row_is_ever_changed_or_removed(pool: PgPool) {
    let books = org(pool).await;
    ok(&books.gateway, retirement("stranger")).await;
    let replica = session(&books.owner, "set session_replication_role = replica").await;

    for table in TABLES {
        let column = if table == "agent" { "uid" } else { "agent_id" };
        let changes = [
            format!("update geekofio.{table} set {column} = {column}"),
            format!("delete from geekofio.{table}"),
            format!("truncate geekofio.{table} cascade"),
        ];
        for sql in &changes {
            for role in [&books.gateway, &books.steward] {
                denied(role, sql.clone()).await;
            }
            for owner in [&books.owner, &replica] {
                refused(owner, sql.clone(), RESTRICT_VIOLATION, None).await;
            }
        }
        for role in [&books.gateway, &books.steward] {
            for sql in [
                format!("select * from geekofio.{table} for update"),
                format!("drop table geekofio.{table} cascade"),
                format!("alter table geekofio.{table} disable trigger all"),
                format!("create rule quiet as on insert to geekofio.{table} do instead nothing"),
            ] {
                denied(role, sql).await;
            }
        }
    }
    let upsert =
        root("boss", false, IN_AN_HOUR) + " on conflict (uid) do update set orchestrator = false";
    denied(&books.steward, upsert).await;
}

#[sqlx::test(migrations = false)]
async fn a_chain_holds_eight_agents_and_no_more(pool: PgPool) {
    let books = empty(pool).await;
    ok(&books.steward, root("0", false, IN_AN_HOUR)).await;
    for depth in 1..8 {
        join(&books.gateway, &(depth - 1).to_string(), &depth.to_string()).await;
    }
    let bounded = Some("agent_depth_bounded");
    refused(&books.gateway, child("8", "7"), CHECK_VIOLATION, bounded).await;
    ok(&books.gateway, child("7b", "6")).await;
}

#[sqlx::test(migrations = false)]
async fn a_replica_session_is_held_to_the_same_rules(pool: PgPool) {
    let books = org(pool).await;
    let gateway = session(
        &books.owner,
        "set session_replication_role = replica; set role geekofio_gateway",
    )
    .await;

    inactive(&gateway, child_of_id("x", "999")).await;
    denied(&gateway, root("x", false, IN_AN_HOUR)).await;
    let longer = child_after("x", "lead", "'1 second'");
    let within = Some("agent_expires_within_parent");
    refused(&gateway, longer, CHECK_VIOLATION, within).await;
    // Foreign keys are off here, and an id not yet used must not be marked in advance.
    let ahead = |table: &str| format!("insert into geekofio.{table} (agent_id) values (999)");
    unactivatable(&gateway, ahead("agent_activation")).await;
    let known = Some("agent_retirement_of_an_agent");
    refused(
        &gateway,
        ahead("agent_retirement"),
        FOREIGN_KEY_VIOLATION,
        known,
    )
    .await;
    join(&gateway, "lead", "x").await;
    ok(&gateway, retirement("x")).await;
}

#[sqlx::test(migrations = false)]
async fn the_registry_is_written_at_read_committed_only(pool: PgPool) {
    let books = org(pool).await;
    ok(&books.gateway, child("proposed", "lead")).await;

    for level in ["repeatable read", "serializable"] {
        for (role, sql) in [
            (&books.steward, root("x", false, IN_AN_HOUR)),
            (&books.gateway, child("x", "lead")),
            (&books.gateway, activation("proposed")),
            (&books.gateway, retirement("lead")),
        ] {
            let sql = format!("begin isolation level {level}; {sql}; commit");
            refused(role, sql, NOT_SUPPORTED, None).await;
            ok(role, "rollback").await;
        }
    }
    ok(&books.gateway, activation("proposed")).await;
}
