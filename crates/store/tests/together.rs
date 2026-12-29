//! Several writes in one transaction commit together or not at all.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::Duration;

use agent::{org, text, tomorrow, uid};
use books::{Books, micros};
use common::approval::{Action, answer, claim, file, publish};
use common::audit::case::Case;
use common::audit::{append, assert_sound, count, request};
use common::{DAY, code};
use geekofio_audit::{ContextValue, Entry, Outcome, ReasonCode};
use geekofio_gateway::cedar_policy::{Context, RestrictedExpression};
use geekofio_store::approval::{self, Claim, MAX_WAIT, RequestId};
use geekofio_store::ledger::{self, Account, LedgerError};
use geekofio_store::{StoreError, Transaction, agents, audit, stop, transaction};
use sqlx::{Connection, PgConnection, PgPool};

/// `org`, with a cap set and money at the top.
async fn funded(pool: PgPool) -> Books {
    let books = org(pool).await;
    ledger::set_cap(&books.steward, micros(100)).await.unwrap();
    ledger::fund(&books.steward, &text("boss"), micros(100), "")
        .await
        .unwrap();
    books
}

async fn propose(books: &Books, name: &str) {
    let expires = tomorrow() - Duration::from_secs(60);
    agents::propose_subordinate(&books.gateway, &uid("boss"), &uid(name), expires)
        .await
        .unwrap();
}

async fn begin(pool: &PgPool) -> Transaction {
    transaction(pool).await.unwrap()
}

async fn done_in(open: &mut Transaction) -> Result<Entry, StoreError> {
    let case = Case::new(&["a"]);
    audit::append_in(open, &request(&case), &Outcome::Done).await
}

async fn held(books: &Books, name: &str) -> i64 {
    let name = text(name);
    ledger::balance(&books.owner, Account::Agent(&name))
        .await
        .unwrap()
}

async fn active(books: &Books, name: &str) -> bool {
    agents::chain(&books.owner, &uid(name)).await.is_ok()
}

/// Proposal, activation, budget and entry: what one carried-out action writes.
async fn create(books: &Books, name: &str) -> Transaction {
    propose(books, name).await;
    let mut open = begin(&books.gateway).await;
    agents::activate_in(&mut open, &uid(name)).await.unwrap();
    // The registry's lock is this session's own, so the ledger's try for it succeeds.
    ledger::delegate_in(&mut open, &text("boss"), &text(name), micros(10), "")
        .await
        .unwrap();
    done_in(&mut open).await.unwrap();
    open
}

#[sqlx::test(migrations = false)]
async fn the_entry_and_the_effects_commit_together(pool: PgPool) {
    let books = funded(pool).await;

    let open = create(&books, "new").await;
    assert_eq!(count(&books.owner).await, 0);
    assert!(!active(&books, "new").await);
    open.commit().await.unwrap();

    assert!(active(&books, "new").await);
    assert_eq!(
        (held(&books, "boss").await, held(&books, "new").await),
        (90, 10)
    );
    assert_eq!(assert_sound(&books.owner).await.count, 1);
}

#[sqlx::test(migrations = false)]
async fn the_entry_and_the_effects_roll_back_together(pool: PgPool) {
    let books = funded(pool).await;

    create(&books, "undone").await.rollback().await.unwrap();
    drop(create(&books, "dropped").await);

    // The next transaction on the same connection sees none of it.
    create(&books, "new").await.commit().await.unwrap();
    for name in ["undone", "dropped"] {
        assert!(!active(&books, name).await, "{name}");
        assert_eq!(held(&books, name).await, 0);
    }
    assert_eq!(held(&books, "boss").await, 90);
    assert_eq!(assert_sound(&books.owner).await.count, 1);
}

/// Whether the registry's lock and the log's are free, asked from a connection of its own.
/// The caller's runtime is blocked meanwhile, so that nothing it has only queued is sent.
fn locks_are_free(pool: &PgPool) -> (bool, bool) {
    const FREE: &str = "
        select pg_try_advisory_xact_lock(hashtextextended('geekofio.agent', 0)),
               pg_try_advisory_xact_lock(7450479463790048372)";
    let options = pool.connect_options();
    let asked = move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut connection = PgConnection::connect_with(&options).await.unwrap();
            sqlx::query_as(FREE).fetch_one(&mut connection).await
        })
    };
    std::thread::spawn(asked).join().unwrap().unwrap()
}

/// Dropping a transaction also rolls it back, but only once the runtime gets to it.
#[sqlx::test(migrations = false)]
async fn the_locks_are_free_as_soon_as_a_rollback_returns(pool: PgPool) {
    let books = funded(pool).await;
    let open = create(&books, "new").await;
    assert_eq!(locks_are_free(&books.owner), (false, false));

    open.rollback().await.unwrap();

    assert_eq!(locks_are_free(&books.owner), (true, true));
    assert!(!active(&books, "new").await);
    assert_eq!(count(&books.owner).await, 0);
    // The pool's one connection is back, and takes the same writes.
    let mut open = begin(&books.gateway).await;
    agents::activate_in(&mut open, &uid("new")).await.unwrap();
    open.commit().await.unwrap();
    assert!(active(&books, "new").await);
}

#[sqlx::test(migrations = false)]
async fn a_request_may_wait_the_longest_wait_and_no_longer(pool: PgPool) {
    let books = funded(pool).await;
    let action = publish();

    let mut open = begin(&books.gateway).await;
    let id = approval::request_in(&mut open, &action.proposal(), MAX_WAIT)
        .await
        .unwrap();
    open.commit().await.unwrap();
    let outcome = claim(&books.gateway, id, &action).await;
    assert!(matches!(outcome, Claim::Pending), "{outcome:?}");

    let mut open = begin(&books.gateway).await;
    let longer = MAX_WAIT + Duration::from_micros(1);
    let filed = approval::request_in(&mut open, &action.proposal(), longer).await;
    assert!(matches!(filed, Err(StoreError::Wait)), "{filed:?}");
}

#[sqlx::test(migrations = false)]
async fn each_kind_of_write_takes_part(pool: PgPool) {
    let books = funded(pool).await;
    create(&books, "new").await.commit().await.unwrap();

    let mut open = begin(&books.gateway).await;
    let (boss, new) = (text("boss"), text("new"));
    agents::retire_in(&mut open, &uid("new")).await.unwrap();
    ledger::give_back_in(&mut open, &new, &boss, micros(4), "")
        .await
        .unwrap();
    ledger::record_cost_in(&mut open, &new, micros(2), "")
        .await
        .unwrap();
    ledger::record_simulated_pay_in(&mut open, &new, micros(1), "")
        .await
        .unwrap();
    open.commit().await.unwrap();
    let mut open = begin(&books.steward).await;
    ledger::fund_in(&mut open, &boss, micros(5), "")
        .await
        .unwrap();
    open.commit().await.unwrap();

    assert!(!active(&books, "new").await);
    assert_eq!(
        (held(&books, "boss").await, held(&books, "new").await),
        (99, 3)
    );
}

/// The write that did not happen takes the one before it along.
async fn assert_spoiled(books: &Books, open: Transaction) {
    let committed = open.commit().await;
    assert!(
        matches!(committed, Err(StoreError::Spoiled)),
        "{committed:?}"
    );
    assert!(!active(books, "new").await);
    assert_eq!(count(&books.owner).await, 0);
}

/// A transaction with a good write in it.
async fn begun(books: &Books) -> Transaction {
    let mut open = begin(&books.gateway).await;
    agents::activate_in(&mut open, &uid("new")).await.unwrap();
    open
}

/// The writes below that the database never sees, or answers without an error, so that only
/// the transaction's own memory of them stops the commit.
#[sqlx::test(migrations = false)]
async fn a_write_that_wrote_nothing_stops_the_commit(pool: PgPool) {
    let books = funded(pool).await;
    propose(&books, "new").await;
    let (boss, nobody) = (text("boss"), text("nobody"));

    let mut open = begun(&books).await;
    let gone = agents::activate_in(&mut open, &uid("nobody")).await;
    assert!(matches!(gone, Err(StoreError::AgentUnknown(_))), "{gone:?}");
    assert_spoiled(&books, open).await;

    let mut open = begun(&books).await;
    let gone = agents::retire_in(&mut open, &uid("nobody")).await;
    assert!(matches!(gone, Err(StoreError::AgentUnknown(_))), "{gone:?}");
    assert_spoiled(&books, open).await;

    let mut open = begun(&books).await;
    let gone = ledger::delegate_in(&mut open, &boss, &nobody, micros(1), "").await;
    assert!(matches!(gone, Err(LedgerError::UnknownAccount)), "{gone:?}");
    // A later write that succeeds does not clear it.
    ledger::record_simulated_pay_in(&mut open, &boss, micros(1), "")
        .await
        .unwrap();
    assert_spoiled(&books, open).await;

    let mut open = begun(&books).await;
    let too_long = Duration::from_secs(31 * 24 * 60 * 60);
    let filed = approval::request_in(&mut open, &publish().proposal(), too_long).await;
    assert!(matches!(filed, Err(StoreError::Wait)), "{filed:?}");
    assert_spoiled(&books, open).await;

    assert_eq!(held(&books, "boss").await, 100);
}

#[sqlx::test(migrations = false)]
async fn a_refused_write_stops_the_commit(pool: PgPool) {
    let books = funded(pool).await;
    propose(&books, "new").await;

    let mut open = begun(&books).await;
    let refused =
        ledger::delegate_in(&mut open, &text("boss"), &text("lead"), micros(101), "").await;
    assert!(
        matches!(refused, Err(LedgerError::WouldOverdraw)),
        "{refused:?}"
    );
    assert_spoiled(&books, open).await;
}

/// The stop's entry is written before the one that is refused, and must not stay without it.
#[sqlx::test(migrations = false)]
async fn a_refused_entry_stops_the_commit(pool: PgPool) {
    let books = funded(pool).await;
    propose(&books, "new").await;
    stop::stop(&books.steward, None).await.unwrap();
    let mut case = Case::new(&["a"]);
    let long = RestrictedExpression::new_string("x".repeat(100_000));
    case.context = Context::from_pairs([("v".to_owned(), long)]).unwrap();

    let mut open = begun(&books).await;
    let refused = audit::append_in(&mut open, &request(&case), &Outcome::Done).await;
    assert!(matches!(refused, Err(StoreError::Audit(_))), "{refused:?}");
    assert_spoiled(&books, open).await;
}

#[sqlx::test(migrations = false)]
async fn an_append_given_up_part_way_stops_the_commit(pool: PgPool) {
    let books = funded(pool).await;
    propose(&books, "new").await;
    let other = common::session(&books.owner, books::AS_GATEWAY).await;
    let mut holding = begin(&other).await;
    done_in(&mut holding).await.unwrap();

    let mut open = begun(&books).await;
    let waited = tokio::time::timeout(Duration::from_millis(200), done_in(&mut open)).await;
    assert!(waited.is_err(), "{waited:?}");
    holding.rollback().await.unwrap();
    assert_spoiled(&books, open).await;
}

#[sqlx::test(migrations = false)]
async fn a_failed_statement_of_the_callers_own_is_not_reported_as_committed(pool: PgPool) {
    let books = funded(pool).await;
    propose(&books, "new").await;

    let mut open = begun(&books).await;
    sqlx::query("select 1/0")
        .execute(&mut *open)
        .await
        .unwrap_err();
    let committed = open.commit().await;

    let Err(StoreError::Database(error)) = committed else {
        panic!("{committed:?}");
    };
    // in_failed_sql_transaction
    assert_eq!(code(&error).as_deref(), Some("25P02"));
    assert!(!active(&books, "new").await);
}

async fn approved(books: &Books, action: &Action, wait: Duration) -> RequestId {
    let id = approval::request(&books.gateway, &action.proposal(), wait)
        .await
        .unwrap();
    answer(&books.steward, id, true).await;
    id
}

async fn claim_in(open: &mut Transaction, id: RequestId, action: &Action) -> Claim {
    approval::claim_in(open, id, &action.proposal()).await
}

#[sqlx::test(migrations = false)]
async fn a_claim_rolled_back_leaves_the_approval_unused(pool: PgPool) {
    let books = funded(pool).await;
    let action = publish();
    let id = approved(&books, &action, DAY).await;

    let mut open = begin(&books.gateway).await;
    let outcome = claim_in(&mut open, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    open.rollback().await.unwrap();

    let mut open = begin(&books.gateway).await;
    let outcome = claim_in(&mut open, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    open.commit().await.unwrap();
    let outcome = claim(&books.gateway, id, &action).await;
    assert!(matches!(outcome, Claim::AlreadyUsed), "{outcome:?}");
}

#[sqlx::test(migrations = false)]
async fn a_claim_that_is_not_approved_stops_the_commit(pool: PgPool) {
    let books = funded(pool).await;
    propose(&books, "new").await;
    let action = publish();
    let id = file(&books.gateway, &action).await;

    let mut open = begun(&books).await;
    let outcome = claim_in(&mut open, id, &action).await;
    assert!(matches!(outcome, Claim::Pending), "{outcome:?}");
    assert_spoiled(&books, open).await;
}

/// The database looks at the expiry again as it commits.
#[sqlx::test(migrations = false)]
async fn an_approval_that_expires_before_the_commit_is_not_used(pool: PgPool) {
    let books = funded(pool).await;
    let action = publish();
    let wait = Duration::from_secs(2);
    let id = approved(&books, &action, wait).await;

    let mut open = begin(&books.gateway).await;
    let outcome = claim_in(&mut open, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    tokio::time::sleep(wait).await;
    let committed = open.commit().await;

    assert!(committed.is_err(), "{committed:?}");
    let used: i64 = sqlx::query_scalar("select count(*) from geekofio.approval_use")
        .fetch_one(&books.owner)
        .await
        .unwrap();
    assert_eq!(used, 0);
}

#[sqlx::test(migrations = false)]
async fn a_request_commits_with_its_entry(pool: PgPool) {
    let books = funded(pool).await;
    let action = publish();

    let mut open = begin(&books.gateway).await;
    let id = approval::request_in(&mut open, &action.proposal(), DAY)
        .await
        .unwrap();
    done_in(&mut open).await.unwrap();
    // The first connection is held by the open transaction.
    let other = common::session(&books.owner, books::AS_GATEWAY).await;
    let unseen = claim(&other, id, &action).await;
    assert!(matches!(unseen, Claim::Unknown), "{unseen:?}");
    open.commit().await.unwrap();

    let outcome = claim(&books.gateway, id, &action).await;
    assert!(matches!(outcome, Claim::Pending), "{outcome:?}");
}

#[sqlx::test(migrations = false)]
async fn a_log_of_every_outcome_reads_back_and_verifies(pool: PgPool) {
    let books = funded(pool).await;
    let allowed = append(&books.gateway).await;
    let case = Case::new(&["a"]);
    let mut naming = request(&case);
    let hash: String = allowed
        .hash
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let context = Context::from_pairs([
        (
            "completesSequence".to_owned(),
            RestrictedExpression::new_long(0),
        ),
        (
            "completesHash".to_owned(),
            RestrictedExpression::new_string(hash.clone()),
        ),
    ])
    .unwrap();
    naming.context = &context;
    let failed = Outcome::Failed {
        reason: ReasonCode::EffectUnknown,
        detail: "no reply".to_owned(),
    };

    let mut open = begin(&books.gateway).await;
    let done = audit::append_in(&mut open, &naming, &Outcome::Done)
        .await
        .unwrap();
    let lost = audit::append_in(&mut open, &naming, &failed).await.unwrap();
    open.commit().await.unwrap();

    assert_eq!(done.outcome, Outcome::Done);
    assert_eq!(lost.outcome, failed);
    assert_eq!(
        done.context.get("completesHash"),
        Some(&ContextValue::String(hash))
    );
    let head = assert_sound(&books.owner).await;
    assert_eq!((head.count, head.hash), (3, lost.hash));

    // As only the owner can, so that the check is of the hash and not of the trigger.
    sqlx::raw_sql(
        "alter table geekofio.audit_entry disable trigger audit_entry_is_final;
         update geekofio.audit_entry set outcome = 'deny' where outcome = 'failed'",
    )
    .execute(&books.owner)
    .await
    .unwrap();
    let altered = audit::verify(&books.owner, &head).await;
    assert!(matches!(altered, Err(StoreError::Audit(_))), "{altered:?}");
}
