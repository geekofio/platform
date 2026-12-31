//! What approves a kind: a person's decision on a request that shows it, and nothing else.

#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/kinds.rs"]
mod named;

use std::time::SystemTime;

use books::*;
use common::approval::{Action, answer, claim, context, file, intact, nested, uid as typed};
use common::{DAY, migrate, run, session};
use geekofio_store::approval::{self, Claim, RequestId};
use geekofio_store::kinds::{self, Kind};
use geekofio_store::{StoreError, agents};
use named::{kind, registry, soon, uid};
use serde_json::json;
use sqlx::PgPool;

async fn root(books: &Books, name: &str, kind: &Kind) {
    let expires = SystemTime::now() + DAY;
    agents::create_root(&books.steward, &uid(name), false, expires, kind)
        .await
        .unwrap();
}

async fn approved(books: &Books, name: &str) -> bool {
    kinds::approved(&books.gateway, name).await.unwrap()
}

async fn approvals(books: &Books) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.agent_kind_approval")
        .fetch_one(&books.owner)
        .await
        .unwrap()
}

/// Registers a kind past the store, as the gateway's role can.
async fn register(books: &Books, kind: &Kind) {
    let name = kind.name();
    let actions = kind.actions().collect::<Vec<_>>().join("','");
    let sql = format!(
        "insert into geekofio.agent_kind (name) values ('{name}');
         insert into geekofio.agent_kind_action (kind_id, action)
         select id, a from geekofio.agent_kind,
                pg_catalog.unnest(array['{actions}']) as listed (a)
          where name = '{name}'"
    );
    ok(&books.gateway, sql).await;
}

/// A request for `action` whose context is `shown`, as the gateway files it.
fn request(action: &str, shown: serde_json::Value) -> Action {
    Action {
        chain: vec![uid("boss")],
        action: typed("Action", action),
        resource: uid("lead"),
        context: context(shown),
    }
}

fn pair(kind: &Kind) -> serde_json::Value {
    json!({ "kindName": kind.name(), "kindActionsHash": kind.actions_hash() })
}

fn create_of(kind: &Kind) -> Action {
    request("createSubordinate", pair(kind))
}

/// The constraint that turns down the steward's approval of request `id`, which stays waiting.
async fn turned_down(books: &Books, id: RequestId) -> Option<String> {
    let filed = intact(&books.steward).await;
    let digest = filed.iter().find(|f| f.id == id).unwrap().digest;
    let refused = approval::decide(&books.steward, id, true, &digest).await;
    assert!(intact(&books.steward).await.iter().any(|f| f.id == id));
    match refused {
        Err(StoreError::Database(error)) => {
            let constraint = error.as_database_error().and_then(|e| e.constraint());
            constraint.map(str::to_owned)
        }
        other => panic!("{other:?}"),
    }
}

const NOT_SHOWN: &str = "agent_kind_approval_of_the_list_shown";

#[sqlx::test(migrations = false)]
async fn a_persons_approval_of_a_create_approves_the_kind_it_shows(pool: PgPool) {
    let books = registry(pool).await;
    // In an order that is not the database's collation, as the hash takes it.
    let asked = kind("asked", &["readTask", "Zed", "readFinding"]);
    let turned = kind("turned", &["writeTask"]);
    register(&books, &asked).await;
    register(&books, &turned).await;

    let first = file(&books.gateway, &create_of(&asked)).await;
    let second = file(&books.gateway, &create_of(&asked)).await;
    let refused = file(&books.gateway, &create_of(&turned)).await;
    assert!(!approved(&books, "asked").await);
    let filed = intact(&books.steward).await;
    assert_eq!(filed[0].strings["kindName"], "asked");
    assert_eq!(filed[0].strings["kindActionsHash"], asked.actions_hash());
    assert_eq!(filed[0].strings.len(), 2);
    assert!(!filed[0].nested_kind);

    answer(&books.steward, refused, false).await;
    assert!(!approved(&books, "turned").await);
    answer(&books.steward, first, true).await;
    assert!(approved(&books, "asked").await);
    answer(&books.steward, second, true).await;

    // One kind, approved once.
    assert_eq!(approvals(&books).await, 1);
    let by: Option<i64> = sqlx::query_scalar("select request_id from geekofio.agent_kind_approval")
        .fetch_one(&books.owner)
        .await
        .unwrap();
    assert_eq!(by, Some(first.0));
    let claimed = claim(&books.gateway, second, &create_of(&asked)).await;
    assert!(matches!(claimed, Claim::Approved), "{claimed:?}");
}

#[sqlx::test(migrations = false)]
async fn no_other_approval_approves_a_kind(pool: PgPool) {
    let books = registry(pool).await;
    let asked = kind("asked", &["readTask"]);
    let other = kind("other", &["writeTask"]);
    register(&books, &asked).await;
    register(&books, &other).await;
    let hash = asked.actions_hash();

    // Another action, a name nothing is registered as, and no kind at all.
    let unregistered = json!({ "kindName": "ghost", "kindActionsHash": hash });
    for action in [
        request("publishExport", pair(&asked)),
        request("createSubordinate", unregistered),
        request("createSubordinate", json!({ "note": "asked" })),
    ] {
        let id = file(&books.gateway, &action).await;
        answer(&books.steward, id, true).await;
    }
    assert_eq!(approvals(&books).await, 0);

    let beside = |name: &str, value: serde_json::Value| {
        let mut shown = pair(&asked);
        shown[name] = value;
        shown
    };
    for shown in [
        // A list that is not the registered one.
        json!({ "kindName": "asked" }),
        json!({ "kindName": "asked", "kindActionsHash": "00" }),
        json!({ "kindName": "asked", "kindActionsHash": 1 }),
        // A second kind nested beside the one at the top, and a kind that is only nested.
        beside("also", pair(&other)),
        json!({ "also": pair(&asked) }),
        // Anything nested at all, where a kind is named.
        beside("also", json!([pair(&other)])),
        beside("tags", json!(["a"])),
        beside("also", json!({})),
    ] {
        let id = file(&books.gateway, &request("createSubordinate", shown.clone())).await;
        let by = turned_down(&books, id).await;
        assert_eq!(by.as_deref(), Some(NOT_SHOWN), "{shown}");
    }
    assert_eq!(approvals(&books).await, 0);

    // The same pair at the top level and alone approves that kind and no other.
    let id = file(&books.gateway, &create_of(&asked)).await;
    answer(&books.steward, id, true).await;
    assert!(approved(&books, "asked").await);
    assert!(!approved(&books, "other").await);
    assert_eq!(approvals(&books).await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_context_that_names_a_kind_twice_approves_nothing(pool: PgPool) {
    let books = registry(pool).await;
    let asked = kind("asked", &["readTask"]);
    register(&books, &asked).await;
    let name = r#"["kindName","string","asked"]"#;
    let hash = format!(r#"["kindActionsHash","string","{}"]"#, asked.actions_hash());
    // Only raw SQL writes these: no context of the store's names anything twice.
    let filing = |nodes: &[&str]| {
        let context = format!(r#"[[null,"record",{}],{}]"#, nodes.len(), nodes.join(","));
        format!(
            "insert into geekofio.approval_request
                 (expires_at, chain, action, resource, context, digest)
             values (now() + interval '1 day', array['a'],
                     'Geekofio::Action::\"createSubordinate\"', 'c', '{context}',
                     decode(repeat('00', 32), 'hex'))
             returning id"
        )
    };
    for nodes in [
        &[name, r#"["kindName","string","ghost"]"#, &hash][..],
        &[name, &hash, r#"["kindActionsHash","string","00"]"#],
    ] {
        let id: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(filing(nodes)))
            .fetch_one(&books.gateway)
            .await
            .unwrap();
        let decision = format!(
            "insert into geekofio.approval_decision (request_id, approved, digest)
             values ({id}, true, decode(repeat('00', 32), 'hex'))"
        );
        refused(&books.steward, decision, CHECK_VIOLATION, Some(NOT_SHOWN)).await;
    }
    assert_eq!(approvals(&books).await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_request_says_whether_a_kind_is_nested_in_it(pool: PgPool) {
    let books = registry(pool).await;
    for (shown, nested) in [
        (json!({ "kindName": "a" }), false),
        (json!({ "tags": ["a"], "window": { "days": 1 } }), false),
        (json!({ "kindName": "a", "tags": [] }), true),
        (json!({ "kindActionsHash": "a", "window": {} }), true),
        (json!({ "a": { "kindName": "a" } }), true),
        (json!({ "a": { "b": { "kindActionsHash": "a" } } }), true),
        (json!({ "a": [[{ "kindName": "a" }]] }), true),
        (json!({ "a": ["kindName"] }), false),
    ] {
        let id = file(&books.gateway, &request("publishExport", shown.clone())).await;
        let filed = intact(&books.steward).await;
        let filed = filed.iter().find(|f| f.id == id).unwrap();
        assert_eq!(filed.nested_kind, nested, "{shown}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_filed_flag_is_read_back_from_its_request(pool: PgPool) {
    let books = registry(pool).await;
    let shown = json!({ "yes": true, "no": false, "word": "true" });
    let id = file(&books.gateway, &request("publishExport", shown)).await;
    let flag = async |id, name| {
        approval::filed_flag(&books.gateway, id, name)
            .await
            .unwrap()
    };
    assert_eq!(flag(id, "yes").await, Some(true));
    assert_eq!(flag(id, "no").await, Some(false));
    assert_eq!(flag(id, "word").await, None);
    assert_eq!(flag(id, "absent").await, None);
    assert_eq!(flag(RequestId(id.0 + 1), "yes").await, None);

    ok(
        &books.owner,
        "update geekofio.approval_request set context = '[]'",
    )
    .await;
    let altered = approval::filed_flag(&books.gateway, id, "yes").await;
    assert!(matches!(altered, Err(StoreError::Altered)), "{altered:?}");
}

#[sqlx::test(migrations = false)]
async fn a_filed_flag_is_read_from_the_deepest_context_allowed(pool: PgPool) {
    let books = registry(pool).await;
    let mut shown = nested(32, true);
    shown["yes"] = json!(true);
    let id = file(&books.gateway, &request("publishExport", shown)).await;
    let flag = approval::filed_flag(&books.gateway, id, "yes").await;
    assert_eq!(flag.unwrap(), Some(true));
}

#[sqlx::test(migrations = false)]
async fn planted_names_reach_no_kind(pool: PgPool) {
    run(&pool, common::planted::PLANTED).await;
    run(
        &pool,
        "create function public.sha256(bytea) returns bytea language sql as
           $$ select case when public.planted() then ''::bytea end $$;
         create function public.encode(bytea, text) returns text language sql as
           $$ select public.planted()::text $$;
         create function public.convert_to(text, name) returns bytea language sql as
           $$ select case when public.planted() then ''::bytea end $$;
         create function public.pg_current_xact_id() returns xid8 language sql as
           $$ select case when public.planted() then pg_catalog.pg_current_xact_id() end $$;
         create function public.json_array_elements(json) returns setof json language sql as
           $$ select case when public.planted() then '1'::json end $$;
         create function public.unnest(text[]) returns setof text language sql as
           $$ select public.planted()::text $$",
    )
    .await;
    migrate(&pool).await;
    let shadowed = "set search_path = public, pg_catalog";
    let gateway = session(&pool, shadowed).await;
    let steward = session(&pool, shadowed).await;
    run(&gateway, "set role geekofio_gateway").await;
    run(&steward, "set role geekofio_steward").await;
    let books = Books {
        owner: pool,
        gateway,
        steward,
    };
    let asked = kind("asked", &["readTask"]);

    let alpha = kind("alpha", &["createSubordinate", "readTask"]);
    root(&books, "boss", &alpha).await;
    agents::propose_subordinate(&books.gateway, &uid("boss"), &uid("lead"), soon(), &asked)
        .await
        .unwrap();
    let id = file(&books.gateway, &create_of(&asked)).await;
    answer(&books.steward, id, true).await;
    assert!(approved(&books, "asked").await);
    approval::filed_flag(&books.gateway, id, "kindName")
        .await
        .unwrap();
    assert_eq!(kinds::public(&books.steward).await.unwrap().len(), 2);
    let found = kinds::find(&books.steward, "asked").await.unwrap();
    assert!(found.is_some());
    agents::activate(&books.gateway, &uid("lead"))
        .await
        .unwrap();
    agents::chain(&books.gateway, &uid("lead")).await.unwrap();

    let called: bool = sqlx::query_scalar(common::planted::CALLED)
        .fetch_one(&books.owner)
        .await
        .unwrap();
    assert!(!called);
}
