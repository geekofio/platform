//! The retirement of a kind: who may, when, what it ends and what the log says of it.

#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/kinds.rs"]
mod named;

use books::*;
use common::audit::{append, assert_sound};
use common::{DAY, check_in, session};
use geekofio_store::kinds::{self, Kind};
use geekofio_store::{StoreError, agents, stop, transaction};
use named::{kind, registry, soon, uid};
use sqlx::PgPool;

const RESTRICT_VIOLATION: &str = "23001";
const BY_THE_STEWARD: &str = "agent_kind_retirement_by_the_steward";
const UNUSED: &str = "agent_kind_retirement_of_an_unused_kind";
const NOT_RETIRED: &str = "agent_kind_not_retired";

fn reader() -> Kind {
    kind("reader", &["readTask"])
}

fn retirement(name: &str) -> String {
    format!(
        "insert into geekofio.agent_kind_retirement (kind_id)
         select id from geekofio.agent_kind where name = '{name}'"
    )
}

async fn root(books: &Books, name: &str, kind: &Kind) -> Result<(), StoreError> {
    agents::create_root(&books.steward, &uid(name), false, soon(), kind).await
}

async fn propose(books: &Books, parent: &str, name: &str) -> Result<(), StoreError> {
    let (parent, name) = (uid(parent), uid(name));
    agents::propose_subordinate(&books.gateway, &parent, &name, soon(), &reader()).await
}

/// `boss` over the proposal `one` of the kind `reader`, which nobody approved.
async fn proposed(pool: PgPool) -> Books {
    let books = registry(pool).await;
    let alpha = kind("alpha", &["readTask", "writeTask"]);
    root(&books, "boss", &alpha).await.unwrap();
    propose(&books, "boss", "one").await.unwrap();
    books
}

async fn retired(books: &Books) -> bool {
    kinds::retired(&books.gateway, "reader").await.unwrap()
}

#[sqlx::test(migrations = false)]
async fn only_the_steward_retires_a_kind_once_and_for_good(pool: PgPool) {
    let books = proposed(pool).await;
    let replica = session(&books.owner, "set session_replication_role = replica").await;
    denied(&books.gateway, retirement("reader")).await;
    for pool in [&books.owner, &replica] {
        let by = Some(BY_THE_STEWARD);
        refused(pool, retirement("reader"), PERMISSION_DENIED, by).await;
    }
    // With the column granted by mistake, the trigger still tells the roles apart.
    ok(
        &books.owner,
        "grant insert (kind_id) on geekofio.agent_kind_retirement to geekofio_gateway",
    )
    .await;
    let by = Some(BY_THE_STEWARD);
    refused(&books.gateway, retirement("reader"), PERMISSION_DENIED, by).await;
    denied(
        &books.steward,
        "insert into geekofio.agent_kind_retirement (kind_id, retired_at) values (1, now())",
    )
    .await;
    assert!(!retired(&books).await);

    ok(&books.steward, retirement("reader")).await;

    assert!(retired(&books).await);
    assert!(!kinds::retired(&books.gateway, "alpha").await.unwrap());
    let again = kinds::retire(&books.steward, "reader").await;
    assert!(
        matches!(&again, Err(StoreError::KindAlreadyRetired(name)) if name == "reader"),
        "{again:?}"
    );
    let unknown = kinds::retire(&books.steward, "ghost").await;
    assert!(
        matches!(&unknown, Err(StoreError::KindUnknown(name)) if name == "ghost"),
        "{unknown:?}"
    );
    let gateway = kinds::retire(&books.gateway, "alpha").await;
    assert!(
        matches!(gateway, Err(StoreError::Database(_))),
        "{gateway:?}"
    );
    for sql in [
        "update geekofio.agent_kind_retirement set kind_id = kind_id",
        "delete from geekofio.agent_kind_retirement",
        "truncate geekofio.agent_kind_retirement",
    ] {
        denied(&books.gateway, sql).await;
        denied(&books.steward, sql).await;
        refused(&books.owner, sql, RESTRICT_VIOLATION, None).await;
        refused(&replica, sql, RESTRICT_VIOLATION, None).await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_kind_an_active_agent_has_is_not_retired(pool: PgPool) {
    let books = proposed(pool).await;
    let in_use = async || {
        refused(
            &books.steward,
            retirement("reader"),
            CHECK_VIOLATION,
            Some(UNUSED),
        )
        .await;
        let refused = kinds::retire(&books.steward, "reader").await;
        assert!(
            matches!(&refused, Err(StoreError::KindInUse(name)) if name == "reader"),
            "{refused:?}"
        );
    };
    // A top-level agent has its kind from the start.
    let alpha = kinds::retire(&books.steward, "alpha").await;
    assert!(matches!(alpha, Err(StoreError::KindInUse(_))), "{alpha:?}");
    root(&books, "reads", &reader()).await.unwrap();
    in_use().await;
    ok(
        &books.owner,
        "alter table geekofio.agent disable trigger agent_is_final;
         update geekofio.agent set expires_at = created_at + interval '1 microsecond'
          where uid like '%reads%';
         alter table geekofio.agent enable always trigger agent_is_final",
    )
    .await;
    // Expired, it is active no more, but the activated subordinate is.
    propose(&books, "boss", "two").await.unwrap();
    agents::activate(&books.gateway, &uid("two")).await.unwrap();
    in_use().await;

    // Retired with its parent, it is not.
    agents::retire(&books.steward, &uid("boss")).await.unwrap();
    kinds::retire(&books.steward, "reader").await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn nothing_is_created_under_a_retired_kind(pool: PgPool) {
    let books = proposed(pool).await;
    ok(&books.owner, APPROVE_PROPOSED).await;
    kinds::retire(&books.steward, "reader").await.unwrap();

    let refused_as_retired = |outcome: Result<(), StoreError>| {
        assert!(
            matches!(outcome, Err(StoreError::KindRetired(_))),
            "{outcome:?}"
        )
    };
    let approval = "insert into geekofio.agent_kind_approval (kind_id)
                    select id from geekofio.agent_kind where name = 'reader'";
    refused(&books.steward, approval, CHECK_VIOLATION, Some(NOT_RETIRED)).await;
    refused_as_retired(propose(&books, "boss", "two").await);
    refused_as_retired(root(&books, "reads", &reader()).await);
    // Proposed before the retirement, it is never started, and it cannot be read.
    refused_as_retired(agents::activate(&books.gateway, &uid("one")).await);
    let proposal = agents::proposal(&books.gateway, &uid("one")).await;
    refused_as_retired(proposal.map(drop));
    let under = "insert into geekofio.agent (uid, parent_id, expires_at, kind_id)
                 select 'x', a.id, a.expires_at, k.id
                   from geekofio.agent a, geekofio.agent_kind k
                  where a.parent_id is null and k.name = 'reader'";
    for pool in [&books.gateway, &books.owner] {
        refused(pool, under, CHECK_VIOLATION, Some(NOT_RETIRED)).await;
    }
    // The name keeps its one meaning.
    let other = kind("reader", &["writeTask"]);
    let differs = root(&books, "reads", &other).await;
    assert!(
        matches!(differs, Err(StoreError::KindDiffers(_))),
        "{differs:?}"
    );
    root(&books, "writes", &kind("writer", &["writeTask"]))
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_retired_kind_a_person_approved_stays_listed_after_a_stop(pool: PgPool) {
    let books = proposed(pool).await;
    ok(&books.owner, APPROVE_PROPOSED).await;
    let listed = async || {
        let public = kinds::public(&books.steward).await.unwrap();
        public
            .into_iter()
            .map(|listed| (listed.kind.name().to_owned(), listed.retired))
            .collect::<Vec<_>>()
    };
    let alpha = ("alpha".to_owned(), false);
    let stopped = stop::stop(&books.steward, None).await.unwrap();
    common::resume(&books.steward, stopped.id, "reviewed")
        .await
        .unwrap();
    // The stop voided its approval, and no agent was created under it.
    assert_eq!(listed().await, std::slice::from_ref(&alpha));

    kinds::retire(&books.steward, "reader").await.unwrap();

    assert_eq!(listed().await, [alpha, ("reader".to_owned(), true)]);
}

#[sqlx::test(migrations = false)]
async fn a_retirement_waits_for_a_creation_in_flight(pool: PgPool) {
    let books = proposed(pool).await;
    ok(&books.owner, APPROVE_PROPOSED).await;
    let mut open = transaction(&books.gateway).await.unwrap();
    agents::activate_in(&mut open, &uid("one")).await.unwrap();
    let steward = session(&books.owner, AS_STEWARD).await;
    let retiring = tokio::spawn(async move { kinds::retire(&steward, "reader").await });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!retiring.is_finished());

    open.commit().await.unwrap();

    let refused = retiring.await.unwrap();
    assert!(
        matches!(refused, Err(StoreError::KindInUse(_))),
        "{refused:?}"
    );
}

/// An approval of `reader` past the registry's checks, for a proposal that is to be started.
const APPROVE_PROPOSED: &str = "
    alter table geekofio.agent_kind_approval disable trigger agent_kind_approval_allowed;
    insert into geekofio.agent_kind_approval (kind_id, after_stop_id)
    select id, 0 from geekofio.agent_kind where name = 'reader';
    alter table geekofio.agent_kind_approval enable always trigger agent_kind_approval_allowed";

#[sqlx::test(migrations = false)]
async fn each_retirement_is_logged_once_at_the_next_append(pool: PgPool) {
    let books = proposed(pool).await;
    check_in(&books.steward, DAY).await;
    append(&books.gateway).await;
    kinds::retire(&books.steward, "reader").await.unwrap();

    append(&books.gateway).await;
    append(&books.gateway).await;

    let logged: Vec<(Vec<String>, String, String, String)> = sqlx::query_as(
        "select chain, resource, outcome, context::text from geekofio.audit_entry
          where action = 'Geekofio::Action::\"retireKind\"'",
    )
    .fetch_all(&books.owner)
    .await
    .unwrap();
    let at: i64 = sqlx::query_scalar(
        "select (pg_catalog.extract('epoch', retired_at) * 1000000)::int8
           from geekofio.agent_kind_retirement",
    )
    .fetch_one(&books.owner)
    .await
    .unwrap();
    let [(chain, resource, outcome, context)] = logged.as_slice() else {
        panic!("{logged:?}");
    };
    assert!(chain.is_empty(), "{chain:?}");
    assert_eq!(resource, "Geekofio::Kind::\"reader\"");
    assert_eq!(outcome, "allow");
    assert!(
        context.contains(&format!("[\"atMicros\",\"long\",{at}]")),
        "{context}"
    );
    assert_sound(&books.gateway).await;
}
