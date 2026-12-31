//! Kinds of agent: approved by making a root or by deciding a request, and listed.

mod common;

use std::time::SystemTime;

use common::store::DAY;
use common::store::approval::{AS_GATEWAY, AS_STEWARD, Action, context, file, uid};
use common::*;
use geekofio_gateway::PolicyFiles;
use geekofio_service::{Call, Config, Gateway, Kind, Outcome};
use geekofio_steward::{DONE, USAGE};
use geekofio_store::charter::{self, Release};
use serde_json::json;
use sqlx::PgPool;

fn root_line<'a>(name: &'a str, kind: &'a str, actions: &'a str) -> [&'a str; 10] {
    [
        "agents",
        "create-root",
        name,
        "--expires",
        "2099-12-31",
        "--kind",
        kind,
        "--actions",
        actions,
        "--yes",
    ]
}

/// A root `boss` of `actions` that holds a dollar, and a gateway with a current lease.
async fn setup(pool: &PgPool, actions: &str) -> Gateway {
    migrate(pool).await;
    check_in(pool, DAY).await;
    done(pool, &root_line("boss", "lead", actions)).await;
    done(pool, &["cap", "set", "300", "--yes"]).await;
    done(pool, &["allowance", "set", "boss", "1", "--yes"]).await;
    let books = session(pool, AS_GATEWAY).await;
    let config = Config {
        approval_threshold_micros: 100,
        approval_wait: DAY,
        key_connections: 8,
    };
    let release = Release {
        version: "v1.0.0".to_owned(),
        commit: [1; 20],
        policies: PolicyFiles::CARRIED.sha256(),
    };
    let steward = session(pool, AS_STEWARD).await;
    charter::adopt(&steward, &release).await.unwrap();
    Gateway::new(PolicyFiles::CARRIED, books, config).unwrap()
}

/// The number of the request that `boss` is held for, on asking for a subordinate.
async fn asked(gateway: &Gateway, name: &str, kind: Kind, budget_micros: i64) -> String {
    let call = Call::CreateSubordinate {
        agent: name.to_owned(),
        expires_at: SystemTime::now() + DAY,
        budget_micros,
        kind,
    };
    match gateway.call(&uid("Agent", "boss"), call).await.unwrap() {
        Outcome::Held(id) => id.0.to_string(),
        other => panic!("not held: {other:?}"),
    }
}

fn kind(name: &str, actions: &str) -> Kind {
    Kind::new(name, actions.split(',')).unwrap()
}

/// Changes a kind's rows, which only the tables' owner can do.
async fn tamper(pool: &PgPool, table: &'static str, sql: &str) {
    let trigger = "trigger agent_kind_is_final";
    let sql = format!(
        "alter table geekofio.{table} disable {trigger}; {sql};
         alter table geekofio.{table} enable always {trigger}"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn the_list_holds_each_approved_kind_and_nothing_else(pool: PgPool) {
    migrate(&pool).await;
    assert_eq!(
        done(&pool, &["kinds", "list"]).await,
        "0 approved, 0 retired\n"
    );
    let gateway = setup(&pool, "readTask,createSubordinate").await;
    done(&pool, &root_line("two", "alpha", "readTask")).await;
    // Asked for and not yet decided.
    asked(&gateway, "new", kind("reader", "readTask"), 1).await;

    assert_eq!(
        done(&pool, &["kinds", "list"]).await,
        "2 approved, 0 retired\n\n  kind      | alpha\n  may       | readTask\n\n  kind      | lead\n  \
         may       | createSubordinate, readTask\n"
    );
}

#[sqlx::test(migrations = false)]
async fn a_kind_no_agent_has_is_retired_and_stays_listed(pool: PgPool) {
    let gateway = setup(&pool, "createSubordinate,readTask").await;
    let reader = kind("reader", "readTask");
    let id = asked(&gateway, "one", reader, 1).await;
    let line = ["kinds", "retire", "reader"];
    let before = rows(&pool).await;
    let output = refused(&pool, &line, "add --yes").await;
    assert_eq!(
        output.out,
        "retire this kind:\n  kind      | reader\n  may       | readTask\nnothing is created \
         under it again, and its name is never used again\n"
    );
    assert_eq!(rows(&pool).await, before);
    let in_use = ["kinds", "retire", "lead", "--yes"];
    refused(&pool, &in_use, "an active agent has the kind lead").await;
    let unknown = ["kinds", "retire", "ghost", "--yes"];
    refused(&pool, &unknown, "no kind is registered as ghost").await;
    assert_eq!(rows(&pool).await, before);

    let out = done(&pool, &[&line[..], &["--yes"]].concat()).await;
    assert!(out.ends_with("retired reader\n"), "{out}");

    let again = [&line[..], &["--yes"]].concat();
    refused(&pool, &again, "already retired").await;
    let root = root_line("two", "reader", "readTask");
    refused(&pool, &root, "is retired").await;
    // Nobody approved it, so it was never on the list, and now it is not.
    let listed = done(&pool, &["kinds", "list"]).await;
    assert!(listed.starts_with("1 approved, 0 retired\n"), "{listed}");
    let out = done(&pool, &["show", &id]).await;
    assert!(out.contains("the kind is retired"), "{out}");
    let digest = value(&out, "  digest    ");
    let approve = ["approve", &id, "--digest", digest, "--yes"];
    refused(&pool, &approve, "cannot be shown: nothing was written").await;
    done(&pool, &["refuse", &id, "--digest", digest, "--yes"]).await;
}

#[sqlx::test(migrations = false)]
async fn a_retired_kind_a_person_approved_is_listed_as_retired(pool: PgPool) {
    let gateway = setup(&pool, "createSubordinate,readTask").await;
    let id = asked(&gateway, "one", kind("reader", "readTask"), 1).await;
    let shown = done(&pool, &["show", &id]).await;
    let digest = value(&shown, "  digest    ");
    done(&pool, &["approve", &id, "--digest", digest, "--yes"]).await;

    done(&pool, &["kinds", "retire", "reader", "--yes"]).await;

    let listed = done(&pool, &["kinds", "list"]).await;
    assert_eq!(
        listed,
        "1 approved, 1 retired\n\n  kind      | lead\n  may       | createSubordinate, \
         readTask\n\n  kind      | reader\n  may       | readTask\n  RETIRED: nothing is \
         created under it.\n"
    );
}

#[sqlx::test(migrations = false)]
async fn a_root_takes_a_registered_kind_only_with_its_list(pool: PgPool) {
    migrate(&pool).await;
    done(&pool, &root_line("one", "reader", "readTask,readFinding")).await;
    let before = rows(&pool).await;

    let other = root_line("two", "reader", "readTask");
    refused(&pool, &other, "registered with another list").await;
    assert_eq!(rows(&pool).await, before);

    done(&pool, &root_line("two", "reader", "readFinding,readTask")).await;
}

#[sqlx::test(migrations = false)]
async fn a_kind_that_is_not_one_is_not_asked_of_the_database(pool: PgPool) {
    migrate(&pool).await;
    let before = rows(&pool).await;
    let many: Vec<String> = (0..65)
        .map(|n: u8| format!("{}{}", char::from(b'a' + n / 26), char::from(b'a' + n % 26)))
        .collect();
    let many = many.join(",");
    for (name, actions) in [
        ("a b", "readTask"),
        ("reader", "read1"),
        ("reader", "readTask,readTasks"),
        ("reader", "readTask,,readFinding"),
        ("reader", ""),
        ("reader", &many),
    ] {
        let output = tool(&pool, &root_line("one", name, actions)).await;
        assert_eq!(output.code, USAGE, "{name:?} {actions:?}: {output:?}");
    }
    let output = tool(&pool, &root_line("one", "reader", "readTasks")).await;
    for named in ["accessCredential, ", "readTask, ", "writeTask"] {
        assert!(output.err.contains(named), "{output:?}");
    }
    let line = root_line("one", "reader", "readTask");
    for missing in [5, 7] {
        let mut short = line.to_vec();
        short.drain(missing..missing + 2);
        assert_eq!(tool(&pool, &short).await.code, USAGE, "{short:?}");
    }
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_held_request_shows_its_kind_and_list_and_approving_it_approves_them(pool: PgPool) {
    let gateway = setup(&pool, "createSubordinate,readTask,writeTask").await;
    let reader = kind("reader", "writeTask,readTask");
    let id = asked(&gateway, "one", reader.clone(), 1).await;

    let out = done(&pool, &["show", &id]).await;
    let (fields, again) = out.split_once("  again, above the digest:").unwrap();
    assert!(
        fields.contains(
            "  kind      | reader\n  may       | readTask, writeTask\n  NEW KIND: approving \
             this request approves it.\n"
        ),
        "{out}"
    );
    assert!(
        again.contains("  new kind  | reader\n  may       | readTask, writeTask\n"),
        "{out}"
    );
    assert!(done(&pool, &["pending"]).await.contains("NEW KIND"));
    let digest = value(&out, "  digest    ");
    done(&pool, &["approve", &id, "--digest", digest, "--yes"]).await;
    let listed = done(&pool, &["kinds", "list"]).await;
    assert!(listed.contains("  kind      | reader\n"), "{listed}");

    // Held for its budget, on the kind approved above.
    let id = asked(&gateway, "two", reader, 101).await;
    let out = done(&pool, &["show", &id]).await;
    assert!(out.contains("  This kind is approved already.\n"), "{out}");
    assert!(out.contains("  kind      | reader\n"), "{out}");
    assert!(
        !out.contains("NEW KIND") && !out.contains("new kind"),
        "{out}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_list_that_cannot_be_shown_cannot_be_approved(pool: PgPool) {
    let gateway = setup(&pool, "createSubordinate,readTask,writeTask").await;
    let id = asked(&gateway, "one", kind("reader", "readTask"), 1).await;
    let shown = done(&pool, &["show", &id]).await;
    assert!(!shown.contains("FOR `refuse` ONLY"), "{shown}");
    let of_reader = "(select id from geekofio.agent_kind where name = 'reader')";
    let mut digest = String::new();

    let cases = [
        (
            "agent_kind_action",
            format!(
                "update geekofio.agent_kind_action set action = 'writeTask'
                  where kind_id = {of_reader}"
            ),
            "not the one the request was filed with",
        ),
        (
            "agent_kind_action",
            format!("delete from geekofio.agent_kind_action where kind_id = {of_reader}"),
            "cannot be read",
        ),
        (
            "agent_kind",
            "update geekofio.agent_kind set name = 'moved' where name = 'reader'".to_owned(),
            "no such kind is registered",
        ),
    ];
    for (table, sql, why) in cases {
        tamper(&pool, table, &sql).await;
        let out = done(&pool, &["show", &id]).await;
        assert!(
            out.contains("  The list of its kind cannot be shown:\n"),
            "{out}"
        );
        assert!(out.contains(why), "{why:?} not in {out}");
        assert!(out.contains(REFUSE_ONLY), "{out}");
        digest = value(&out, "  digest    ").to_owned();
        let before = rows(&pool).await;
        let approve = ["approve", &id, "--digest", &digest, "--yes"];
        refused(&pool, &approve, "cannot be shown: nothing was written").await;
        assert_eq!(rows(&pool).await, before);
    }
    // Refusing it approves nothing, so it stays open to the steward.
    let refuse = ["refuse", &id, "--digest", &digest, "--yes"];
    assert_eq!(tool(&pool, &refuse).await.code, DONE);
    assert_eq!(done(&pool, &["pending"]).await, "0 waiting\n");
}

/// What stands under the digest of a request that can only be refused.
const REFUSE_ONLY: &str = "  FOR `refuse` ONLY: the list of its kind cannot be shown,\n  \
                           so `approve` will not take this digest.\n";

/// A request by `boss` to create a subordinate, with `shown` for its context.
fn filed(shown: serde_json::Value) -> Action {
    Action {
        chain: vec![uid("Agent", "boss")],
        action: uid("Action", "createSubordinate"),
        resource: uid("Agent", "one"),
        context: context(shown),
    }
}

fn pair(kind: &Kind) -> serde_json::Value {
    json!({ "kindName": kind.name(), "kindActionsHash": kind.actions_hash() })
}

/// Registers a kind as raw SQL can, with names no build knows.
async fn register(pool: &PgPool, kind: &Kind) {
    let name = kind.name();
    let actions = kind.actions().collect::<Vec<_>>().join("','");
    let sql = format!(
        "insert into geekofio.agent_kind (name) values ('{name}');
         insert into geekofio.agent_kind_action (kind_id, action)
         select id, a from geekofio.agent_kind,
                pg_catalog.unnest(array['{actions}']) as listed (a)
          where name = '{name}'"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_nested_kind_cannot_be_approved(pool: PgPool) {
    migrate(&pool).await;
    let books = session(&pool, AS_GATEWAY).await;
    let shown = kind("shown", "readTask");
    let hidden = kind("hidden", "writeTask");
    register(&pool, &shown).await;
    register(&pool, &hidden).await;
    let mut beside = pair(&shown);
    beside["also"] = pair(&hidden);

    for context in [beside, json!({ "also": pair(&hidden) })] {
        let id = file(&books, &filed(context)).await;
        let number = id.0.to_string();
        let out = done(&pool, &["show", &number, "--full"]).await;
        assert!(out.contains("nests a record or set"), "{out}");
        assert!(out.contains(REFUSE_ONLY), "{out}");
        let digest = value(&out, "  digest    ");
        let before = rows(&pool).await;
        let approve = ["approve", &number, "--digest", digest, "--yes"];
        refused(&pool, &approve, "cannot be shown: nothing was written").await;
        assert_eq!(rows(&pool).await, before);
    }

    let id = file(&books, &filed(pair(&shown))).await.0.to_string();
    let out = done(&pool, &["show", &id]).await;
    let digest = value(&out, "  digest    ");
    done(&pool, &["approve", &id, "--digest", digest, "--yes"]).await;
    let listed = done(&pool, &["kinds", "list"]).await;
    assert!(listed.starts_with("1 approved, 0 retired\n"), "{listed}");
    assert!(listed.contains("  kind      | shown\n"), "{listed}");
}

#[sqlx::test(migrations = false)]
async fn a_list_cut_short_withholds_the_digest(pool: PgPool) {
    let long: Vec<String> = (0..20)
        .map(|n: u8| format!("{}{}", "readEverything".repeat(3), char::from(b'a' + n)))
        .collect();
    let long = kind("reader", &long.join(","));
    migrate(&pool).await;
    let books = session(&pool, AS_GATEWAY).await;
    // Longer than any list of the actions this build knows.
    register(&pool, &long).await;
    let id = file(&books, &filed(pair(&long))).await.0.to_string();

    let out = done(&pool, &["show", &id]).await;
    let (fields, _) = out.split_once("  again, above the digest:").unwrap();
    let may = fields.split_once("  may       | ").unwrap().1;
    assert!(may.contains("[cut: "), "{out}");
    assert!(
        out.contains("digest    withheld until all of it is shown"),
        "{out}"
    );

    let out = done(&pool, &["show", &id, "--full"]).await;
    assert_eq!(value(&out, "  digest    ").len(), 64);

    // A second field cut beside the list withholds it just the same.
    let mut noted = pair(&long);
    noted["note"] = "n".repeat(600).into();
    let id = file(&books, &filed(noted)).await.0.to_string();
    let out = done(&pool, &["show", &id]).await;
    assert!(
        out.contains("digest    withheld until all of it is shown"),
        "{out}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_list_that_cannot_be_read_is_not_published(pool: PgPool) {
    migrate(&pool).await;
    done(&pool, &root_line("one", "reader", "readTask")).await;
    tamper(
        &pool,
        "agent_kind_action",
        "delete from geekofio.agent_kind_action",
    )
    .await;

    untrusted(&pool, &["kinds", "list"], "cannot be read").await;
}
