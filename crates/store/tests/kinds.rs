//! Kinds of agent: what a list holds, who has approved it, and what a chain reads of it.

#[path = "common/ledger.rs"]
mod books;
mod common;

use std::sync::OnceLock;
use std::time::SystemTime;

use books::*;
use common::approval::uid as named;
use common::{DAY, migrate, session};
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_store::kinds::{self, Kind, MAX_KIND_ACTIONS};
use geekofio_store::{StoreError, agents, transaction};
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

fn later() -> SystemTime {
    SystemTime::now() + DAY
}

/// The same for every subordinate, so that none outlives its parent.
fn soon() -> SystemTime {
    static SOON: OnceLock<SystemTime> = OnceLock::new();
    *SOON.get_or_init(|| SystemTime::now() + DAY / 2)
}

async fn root(books: &Books, name: &str, kind: &Kind) {
    agents::create_root(&books.steward, &uid(name), false, later(), kind)
        .await
        .unwrap();
}

async fn propose(books: &Books, parent: &str, name: &str, kind: &Kind) -> Result<(), StoreError> {
    agents::propose_subordinate(&books.gateway, &uid(parent), &uid(name), soon(), kind).await
}

async fn join(books: &Books, parent: &str, name: &str, kind: &Kind) {
    propose(books, parent, name, kind).await.unwrap();
    agents::activate(&books.gateway, &uid(name)).await.unwrap();
}

async fn count(pool: &PgPool, table: &'static str) -> i64 {
    let sql = sqlx::AssertSqlSafe(format!("select count(*) from geekofio.{table}"));
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn approved(books: &Books, name: &str) -> bool {
    kinds::approved(&books.gateway, name, None).await.unwrap()
}

#[test]
fn a_kind_is_a_plain_name_and_a_bounded_list_of_actions() {
    let longest = "a".repeat(64);
    for name in ["a", "A.b_c-9", &longest] {
        assert_eq!(kind(name, &["readTask"]).name(), name);
    }
    assert!(Kind::new("a", [longest.as_str()]).is_ok());
    for name in ["", "a b", "á", "a\n", "a\"", &"a".repeat(65)] {
        let refused = Kind::new(name, ["readTask"]);
        assert!(matches!(refused, Err(StoreError::KindName)), "{name:?}");
    }
    for action in [
        "",
        "read task",
        "read1",
        "a.b",
        "a_b",
        "a-b",
        "á",
        &"a".repeat(65),
    ] {
        let refused = Kind::new("a", ["readTask", action]);
        assert!(
            matches!(refused, Err(StoreError::KindActions)),
            "{action:?}"
        );
    }
    let none = Kind::new("a", Vec::<String>::new());
    assert!(matches!(none, Err(StoreError::KindActions)), "{none:?}");
    let distinct = |count: usize| {
        (0..count).map(|n| {
            let letter = |n: usize| char::from(b'a' + u8::try_from(n % 26).unwrap());
            format!("{}{}", letter(n / 26), letter(n))
        })
    };
    assert!(Kind::new("a", distinct(MAX_KIND_ACTIONS)).is_ok());
    let over = Kind::new("a", distinct(MAX_KIND_ACTIONS + 1));
    assert!(matches!(over, Err(StoreError::KindActions)), "{over:?}");
}

#[test]
fn a_list_reads_in_order_once_each() {
    let listed = kind("a", &["writeTask", "readTask", "writeTask", "Zed"]);
    assert_eq!(
        listed.actions().collect::<Vec<_>>(),
        ["Zed", "readTask", "writeTask"]
    );
    assert!(listed.may("readTask") && !listed.may("readtask") && !listed.may("read"));
    // `printf 'readTask,writeTask' | shasum -a 256`
    assert_eq!(
        kind("a", &["writeTask", "readTask"]).actions_hash(),
        "7b7de46d676deaaab039502a1ce1c8ded446e3911fd7e94ec78ad25b6f70d4e1"
    );
}

#[test]
fn a_child_is_within_a_parent_that_has_every_action_of_its() {
    let wide = kind("wide", &["readTask", "writeTask"]);
    let narrow = kind("narrow", &["readTask"]);
    let other = kind("other", &["readFinding"]);
    assert!(kinds::within(&narrow, &wide));
    assert!(kinds::within(
        &wide,
        &kind("same", &["writeTask", "readTask"])
    ));
    assert!(!kinds::within(&wide, &narrow));
    assert!(!kinds::within(&other, &wide));
}

#[sqlx::test(migrations = false)]
async fn a_name_takes_one_list(pool: PgPool) {
    let books = registry(pool).await;
    let first = kind("reader", &["readTask", "readFinding"]);
    let propose = async |kind: Kind| {
        let mut open = transaction(&books.gateway).await.unwrap();
        let proposed = kinds::propose_in(&mut open, &kind).await;
        (proposed, open.commit().await)
    };
    let (proposed, committed) = propose(first.clone()).await;
    proposed.unwrap();
    committed.unwrap();
    let (proposed, committed) = propose(kind("reader", &["readFinding", "readTask"])).await;
    proposed.unwrap();
    committed.unwrap();

    for actions in [
        &["readTask"][..],
        &["readTask", "readFinding", "writeTask"],
        &["readTask", "writeTask"],
    ] {
        let (proposed, committed) = propose(kind("reader", actions)).await;
        assert!(
            matches!(&proposed, Err(StoreError::KindDiffers(name)) if name == "reader"),
            "{proposed:?}"
        );
        assert!(
            matches!(committed, Err(StoreError::Spoiled)),
            "{committed:?}"
        );
    }
    let found = kinds::find(&books.gateway, "reader").await.unwrap();
    assert_eq!(found, Some(first));
    assert_eq!(kinds::find(&books.gateway, "writer").await.unwrap(), None);
    assert_eq!(count(&books.owner, "agent_kind_action").await, 2);
    // Proposing approves nothing.
    assert!(!approved(&books, "reader").await);
    assert_eq!(kinds::public(&books.gateway).await.unwrap(), []);
}

#[sqlx::test(migrations = false)]
async fn a_refused_registration_leaves_no_kind(pool: PgPool) {
    let books = registry(pool).await;
    let reader = kind("reader", &["readTask"]);
    let writer = kind("writer", &["writeTask"]);
    agents::create_root(&books.steward, &uid("boss"), true, later(), &reader)
        .await
        .unwrap();

    let second = agents::create_root(&books.steward, &uid("two"), true, later(), &writer).await;
    assert!(
        matches!(second, Err(StoreError::AgentSecondOrchestrator)),
        "{second:?}"
    );
    let taken = propose(&books, "boss", "boss", &writer).await;
    assert!(matches!(taken, Err(StoreError::AgentTaken(_))), "{taken:?}");
    let orphan = propose(&books, "ghost", "x", &writer).await;
    assert!(
        matches!(orphan, Err(StoreError::AgentUnknown(_))),
        "{orphan:?}"
    );
    assert_eq!(count(&books.owner, "agent_kind").await, 1);

    let differs = kind("reader", &["writeTask"]);
    let refused = propose(&books, "boss", "lead", &differs).await;
    assert!(
        matches!(refused, Err(StoreError::KindDiffers(_))),
        "{refused:?}"
    );
    let refused = agents::create_root(&books.steward, &uid("two"), false, later(), &differs).await;
    assert!(
        matches!(refused, Err(StoreError::KindDiffers(_))),
        "{refused:?}"
    );
    assert_eq!(count(&books.owner, "agent").await, 1);
    propose(&books, "boss", "lead", &writer).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn making_a_root_approves_its_kind_once(pool: PgPool) {
    let books = registry(pool).await;
    let reader = kind("reader", &["readTask"]);
    root(&books, "boss", &kind("alpha", &["writeTask"])).await;
    // Proposed by an agent first, then approved by the person who makes a root of it.
    propose(&books, "boss", "asked", &reader).await.unwrap();
    assert!(!approved(&books, "reader").await);

    root(&books, "one", &reader).await;
    root(&books, "two", &reader).await;
    root(&books, "three", &kind("Zed", &["writeTask", "readTask"])).await;

    assert!(approved(&books, "reader").await);
    assert!(!approved(&books, "nobody").await);
    assert_eq!(count(&books.owner, "agent_kind_approval").await, 3);
    let public = kinds::public(&books.steward).await.unwrap();
    assert_eq!(
        public,
        [
            kind("Zed", &["readTask", "writeTask"]),
            kind("alpha", &["writeTask"]),
            reader
        ]
    );
}

#[sqlx::test(migrations = false)]
async fn a_chain_carries_each_agents_kind(pool: PgPool) {
    let books = registry(pool).await;
    let narrow = kind("narrow", &["createSubordinate"]);
    let wide = kind("wide", &["createSubordinate", "readTask"]);
    root(&books, "top", &narrow).await;
    root(&books, "other", &wide).await;
    // Wider than its parent's, which only a caller that goes past the service can register.
    join(&books, "top", "mid", &wide).await;
    join(&books, "mid", "low", &wide).await;

    let chain = agents::chain(&books.gateway, &uid("low")).await.unwrap();
    let held: Vec<_> = chain.agents().iter().map(|agent| &agent.kind).collect();
    assert_eq!(held, [&narrow, &wide, &wide]);
    assert_eq!(kinds::allows(&chain, "createSubordinate"), Ok(()));
    // Only the grandparent lacks it.
    assert_eq!(kinds::allows(&chain, "readTask"), Err(&uid("top")));
    assert_eq!(kinds::allows(&chain, "writeTask"), Err(&uid("top")));

    join(&books, "other", "under", &narrow).await;
    let chain = agents::chain(&books.gateway, &uid("under")).await.unwrap();
    assert_eq!(kinds::allows(&chain, "readTask"), Err(&uid("under")));
}

#[sqlx::test(migrations = false)]
async fn only_a_proposal_may_be_of_a_kind_nobody_approved(pool: PgPool) {
    let books = registry(pool).await;
    let reader = kind("reader", &["readTask"]);
    let writer = kind("writer", &["writeTask"]);
    root(&books, "boss", &reader).await;
    propose(&books, "boss", "lead", &writer).await.unwrap();

    let proposal = agents::proposal(&books.gateway, &uid("lead"))
        .await
        .unwrap();
    assert_eq!(proposal.kind(), Some(&writer));
    // Activated past the service, it still may not act, nor may anything below it.
    agents::activate(&books.gateway, &uid("lead"))
        .await
        .unwrap();
    let refused = agents::chain(&books.gateway, &uid("lead")).await;
    assert!(
        matches!(&refused, Err(StoreError::KindUnapproved(agent)) if agent.contains("lead")),
        "{refused:?}"
    );
    propose(&books, "lead", "worker", &reader).await.unwrap();
    let below = agents::proposal(&books.gateway, &uid("worker")).await;
    assert!(
        matches!(below, Err(StoreError::KindUnapproved(_))),
        "{below:?}"
    );
    root(&books, "writes", &writer).await;
    agents::chain(&books.gateway, &uid("lead")).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_kind_that_cannot_be_read_refuses_the_chain(pool: PgPool) {
    let books = registry(pool).await;
    let reader = kind("reader", &["readTask"]);
    root(&books, "boss", &reader).await;
    propose(&books, "boss", "lead", &kind("writer", &["writeTask"]))
        .await
        .unwrap();
    let tamper = async |sql: &str| {
        let off = "alter table geekofio.agent_kind_action disable trigger agent_kind_is_final";
        let on = "alter table geekofio.agent_kind_action enable always trigger agent_kind_is_final";
        ok(&books.owner, format!("{off}; {sql}; {on}")).await;
    };
    let unreadable = async |name: &str| {
        let of = |error: &StoreError| matches!(error, StoreError::KindUnreadable(_));
        let proposal = agents::proposal(&books.gateway, &uid("lead")).await;
        assert!(matches!(&proposal, Err(e) if of(e)), "{proposal:?}");
        let found = kinds::find(&books.gateway, name).await;
        assert!(matches!(&found, Err(e) if of(e)), "{found:?}");
    };

    ok(
        &books.owner,
        "alter table geekofio.agent_kind_action drop constraint agent_kind_action_plain",
    )
    .await;
    tamper("update geekofio.agent_kind_action set action = 'read task'").await;
    unreadable("reader").await;
    let chain = agents::chain(&books.gateway, &uid("boss")).await;
    assert!(
        matches!(chain, Err(StoreError::KindUnreadable(_))),
        "{chain:?}"
    );
    let public = kinds::public(&books.gateway).await;
    assert!(
        matches!(&public, Err(StoreError::KindUnreadable(name)) if name == "reader"),
        "{public:?}"
    );

    // No list at all is no list that permits nothing.
    tamper("delete from geekofio.agent_kind_action").await;
    unreadable("writer").await;
    let chain = agents::chain(&books.gateway, &uid("boss")).await;
    assert!(
        matches!(&chain, Err(StoreError::KindUnreadable(agent)) if agent.contains("boss")),
        "{chain:?}"
    );
    // The line is still there for the log of a refusal.
    let line = agents::lineage(&books.gateway, &uid("lead")).await.unwrap();
    assert_eq!(line, [uid("boss"), uid("lead")]);

    ok(
        &books.owner,
        "revoke select on geekofio.agent_kind_action from geekofio_gateway",
    )
    .await;
    let chain = agents::chain(&books.gateway, &uid("boss")).await;
    assert!(matches!(chain, Err(StoreError::Database(_))), "{chain:?}");
}
