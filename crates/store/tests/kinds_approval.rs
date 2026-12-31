//! What approves a kind: a person's decision on a request that shows it, and nothing else.

#[path = "common/ledger.rs"]
mod books;
mod common;

use std::sync::OnceLock;
use std::time::SystemTime;

use books::*;
use common::approval::{Action, answer, claim, context, file, intact, uid as named};
use common::{DAY, migrate, run, session};
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_store::approval::Claim;
use geekofio_store::kinds::{self, Kind};
use geekofio_store::{StoreError, agents};
use serde_json::json;
use sqlx::PgPool;

async fn registry(pool: PgPool) -> Books {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    Books {
        owner: pool,
        gateway,
        steward,
    }
}

fn kind(name: &str, actions: &[&str]) -> Kind {
    Kind::new(name, actions.iter().copied()).unwrap()
}

fn uid(name: &str) -> EntityUid {
    named("Agent", name)
}

async fn root(books: &Books, name: &str, kind: &Kind) {
    let expires = SystemTime::now() + DAY;
    agents::create_root(&books.steward, &uid(name), false, expires, kind)
        .await
        .unwrap();
}

async fn propose(books: &Books, parent: &str, name: &str, kind: &Kind) {
    // The same for every subordinate, so that none outlives its parent.
    static SOON: OnceLock<SystemTime> = OnceLock::new();
    let soon = *SOON.get_or_init(|| SystemTime::now() + DAY / 2);
    agents::propose_subordinate(&books.gateway, &uid(parent), &uid(name), soon, kind)
        .await
        .unwrap();
}

async fn approved(books: &Books, name: &str) -> bool {
    kinds::approved(&books.gateway, name, None).await.unwrap()
}

/// A request for `action` whose context is `shown`, as the gateway files it.
fn request(action: &str, shown: serde_json::Value) -> Action {
    Action {
        chain: vec![uid("boss")],
        action: named("Action", action),
        resource: uid("lead"),
        context: context(shown),
    }
}

fn create_of(kind: &Kind) -> Action {
    let shown = json!({ "kindName": kind.name(), "kindActionsHash": kind.actions_hash() });
    request("createSubordinate", shown)
}

#[sqlx::test(migrations = false)]
async fn a_persons_approval_of_a_create_approves_the_kind_it_shows(pool: PgPool) {
    let books = registry(pool).await;
    // In an order that is not the database's collation, as the hash takes it.
    let asked = kind("asked", &["readTask", "Zed", "readFinding"]);
    let turned_down = kind("turned", &["writeTask"]);
    root(&books, "boss", &kind("alpha", &["writeTask"])).await;
    propose(&books, "boss", "lead", &asked).await;
    propose(&books, "boss", "peer", &turned_down).await;

    let first = file(&books.gateway, &create_of(&asked)).await;
    let second = file(&books.gateway, &create_of(&asked)).await;
    let refused = file(&books.gateway, &create_of(&turned_down)).await;
    assert!(!approved(&books, "asked").await);
    let filed = intact(&books.steward).await;
    assert_eq!(filed[0].strings["kindName"], "asked");
    assert_eq!(filed[0].strings["kindActionsHash"], asked.actions_hash());
    assert_eq!(filed[0].strings.len(), 2);

    answer(&books.steward, refused, false).await;
    assert!(!approved(&books, "turned").await);
    answer(&books.steward, first, true).await;
    assert!(approved(&books, "asked").await);
    answer(&books.steward, second, true).await;

    let row: (i64, Option<i64>) = sqlx::query_as(
        "select count(*), max(p.request_id) from geekofio.agent_kind_approval p
           join geekofio.agent_kind k on k.id = p.kind_id where k.name = 'asked'",
    )
    .fetch_one(&books.owner)
    .await
    .unwrap();
    assert_eq!(row, (1, Some(first.0)));
    // A claim reads what its request was filed on: neither had an approval before it.
    let before = async |name, request| {
        kinds::approved(&books.gateway, name, Some(request))
            .await
            .unwrap()
    };
    assert!(!before("asked", first).await);
    assert!(!before("asked", second).await);
    let after = file(&books.gateway, &create_of(&asked)).await;
    assert!(before("asked", after).await);
    // A root's approval is older than the requests that follow it, and no older.
    assert!(before("alpha", first).await);
    root(&books, "writes", &turned_down).await;
    assert!(!before("turned", after).await);
    let claimed = claim(&books.gateway, second, &create_of(&asked)).await;
    assert!(matches!(claimed, Claim::Approved), "{claimed:?}");
}

#[sqlx::test(migrations = false)]
async fn no_other_approval_approves_a_kind(pool: PgPool) {
    let books = registry(pool).await;
    let asked = kind("asked", &["readTask"]);
    root(&books, "boss", &kind("alpha", &["writeTask"])).await;
    propose(&books, "boss", "lead", &asked).await;
    let hash = asked.actions_hash();

    // Another action, a name nothing is registered as, and no kind at all.
    let shown = json!({ "kindName": "asked", "kindActionsHash": hash });
    let unregistered = json!({ "kindName": "ghost", "kindActionsHash": hash });
    for action in [
        request("publishExport", shown),
        request("createSubordinate", unregistered),
        request("createSubordinate", json!({ "note": "asked" })),
    ] {
        let id = file(&books.gateway, &action).await;
        answer(&books.steward, id, true).await;
    }
    assert!(!approved(&books, "asked").await);

    // A list that is not the registered one approves nothing, and the decision is not made.
    for shown in [
        json!({ "kindName": "asked" }),
        json!({ "kindName": "asked", "kindActionsHash": "00" }),
        json!({ "kindName": "asked", "kindActionsHash": 1 }),
    ] {
        let id = file(&books.gateway, &request("createSubordinate", shown)).await;
        let filed = intact(&books.steward).await;
        let digest = filed.iter().find(|f| f.id == id).unwrap().digest;
        let refused = geekofio_store::approval::decide(&books.steward, id, true, &digest).await;
        let named = match &refused {
            Err(StoreError::Database(error)) => {
                error.as_database_error().and_then(|e| e.constraint())
            }
            _ => None,
        };
        assert_eq!(
            named,
            Some("agent_kind_approval_of_the_list_shown"),
            "{refused:?}"
        );
        assert!(intact(&books.steward).await.iter().any(|f| f.id == id));
    }
    assert!(!approved(&books, "asked").await);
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

    root(&books, "boss", &kind("alpha", &["createSubordinate"])).await;
    propose(&books, "boss", "lead", &asked).await;
    let id = file(&books.gateway, &create_of(&asked)).await;
    answer(&books.steward, id, true).await;
    assert!(approved(&books, "asked").await);
    kinds::approved(&books.gateway, "asked", Some(id))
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
