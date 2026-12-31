//! Kinds of agent: approved by making a root or by deciding a request, and listed.

mod common;

use std::time::SystemTime;

use common::store::approval::{AS_GATEWAY, Action, context, file, uid};
use common::store::{DAY, charter_engine};
use common::*;
use geekofio_service::{Call, Config, Gateway, Kind, Outcome};
use geekofio_steward::{DONE, USAGE};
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
    done(pool, &["fund", "boss", "1", "--yes"]).await;
    let books = session(pool, AS_GATEWAY).await;
    let config = Config {
        approval_threshold_micros: 100,
        approval_wait: DAY,
        key_connections: 8,
    };
    Gateway::new(charter_engine(), books, config).unwrap()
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
    assert_eq!(done(&pool, &["kinds", "list"]).await, "0 approved\n");
    let gateway = setup(&pool, "readTask,createSubordinate").await;
    done(&pool, &root_line("two", "alpha", "readTask")).await;
    // Asked for and not yet decided.
    asked(&gateway, "new", kind("reader", "readTask"), 1).await;

    assert_eq!(
        done(&pool, &["kinds", "list"]).await,
        "2 approved\n\n  kind      | alpha\n  may       | readTask\n\n  kind      | lead\n  \
         may       | createSubordinate, readTask\n"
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
        ("reader", "readTask,,readFinding"),
        ("reader", ""),
        ("reader", &many),
    ] {
        let output = tool(&pool, &root_line("one", name, actions)).await;
        assert_eq!(output.code, USAGE, "{name:?} {actions:?}: {output:?}");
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
             this request approves it for good.\n"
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
    let digest = value(&shown, "  digest    ");
    let of_reader = "(select id from geekofio.agent_kind where name = 'reader')";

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
        assert!(
            out.contains("  digest    withheld: the list of its kind cannot be shown\n"),
            "{out}"
        );
        assert!(!out.contains(digest), "{out}");
        let before = rows(&pool).await;
        let approve = ["approve", &id, "--digest", digest, "--yes"];
        refused(&pool, &approve, "cannot be shown: nothing was written").await;
        assert_eq!(rows(&pool).await, before);
    }
    // Refusing it approves nothing, so it stays open to the steward.
    let refuse = ["refuse", &id, "--digest", digest, "--yes"];
    assert_eq!(tool(&pool, &refuse).await.code, DONE);
}

#[sqlx::test(migrations = false)]
async fn a_list_cut_short_withholds_the_digest(pool: PgPool) {
    let long: Vec<String> = (0..20)
        .map(|n: u8| format!("{}{}", "readEverything".repeat(3), char::from(b'a' + n)))
        .collect();
    let long = long.join(",");
    let gateway = setup(&pool, &format!("createSubordinate,{long}")).await;
    let id = asked(&gateway, "one", kind("reader", &long), 1).await;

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
    let books = session(&pool, AS_GATEWAY).await;
    let noted = Action {
        chain: vec![uid("Agent", "boss")],
        action: uid("Action", "createSubordinate"),
        resource: uid("Agent", "one"),
        context: context(json!({
            "kindName": "reader",
            "kindActionsHash": kind("reader", &long).actions_hash(),
            "note": "n".repeat(600),
        })),
    };
    let id = file(&books, &noted).await.0.to_string();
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
