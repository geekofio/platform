//! The anchoring job against a real log.

#[path = "../../store/tests/common/mod.rs"]
mod common;
mod scratch;

use std::fs;
use std::io;
use std::sync::Mutex;
use std::time::Duration;

use common::audit::{append, assert_sound, count, rehash};
use common::{code, migrate, run, session};
use geekofio_anchor::{
    AnchorError, AnchorStore, Directory, DirectoryLock, Mode, Outcome, Report, StorageError,
    anchor_once,
};
use geekofio_audit::{AuditError, Entry, Head};
use geekofio_store::StoreError;
use scratch::Scratch;
use sqlx::PgPool;

const AS_AUDITOR: &str = "set role geekofio_auditor";
// The role cannot write, and nor can anything in the session.
const READER: &str = "set role geekofio_auditor; set default_transaction_read_only = on";

struct Fixture {
    owner: PgPool,
    reader: PgPool,
    scratch: Scratch,
    store: Directory,
    log: Vec<Entry>,
}

impl Fixture {
    async fn new(owner: PgPool) -> Self {
        migrate(&owner).await;
        let reader = session(&owner, READER).await;
        let scratch = Scratch::new();
        let store = Directory::new(scratch.path());
        Self {
            owner,
            reader,
            scratch,
            store,
            log: Vec::new(),
        }
    }

    async fn grow(&mut self, to: usize) {
        while self.log.len() < to {
            self.log.push(append(&self.owner).await);
        }
    }

    async fn run(&self, mode: Mode) -> Result<Outcome, AnchorError> {
        let report = anchor_once(&self.reader, &self.store, mode).await?;
        assert_eq!(report.recovered, []);
        Ok(report.outcome)
    }

    /// What a run that died before naming its head leaves behind.
    fn leftover(&self, head: Head) {
        self.scratch.write(".pending-1-0", &head.to_line());
    }

    fn at(&self, count: usize) -> Head {
        Head::of(self.log[..count].last()).unwrap()
    }

    /// Anchored at 3 and at 6 entries, with 8 in the log.
    async fn anchored_twice(owner: PgPool) -> Self {
        let mut fixture = Self::new(owner).await;
        fixture.grow(3).await;
        fixture.run(Mode::FirstRun).await.unwrap();
        fixture.grow(6).await;
        fixture.run(Mode::Ordinary).await.unwrap();
        fixture.grow(8).await;
        fixture
    }

    /// Runs, expecting a refusal that leaves the store as it was.
    async fn refusal(&self, mode: Mode) -> AnchorError {
        // A run creates the lock file whether or not it goes on.
        drop(self.store.lock().await.unwrap());
        let before = self.scratch.contents();
        let refused = self.run(mode).await.unwrap_err();
        assert_eq!(self.scratch.contents(), before, "{refused:?}");
        refused
    }
}

async fn owner_may_edit(pool: &PgPool) {
    run(
        pool,
        "alter table geekofio.audit_entry disable trigger user",
    )
    .await;
}

/// Changes one entry and recomputes every hash from it on.
async fn rewrite(fixture: &Fixture, from: usize) {
    owner_may_edit(&fixture.owner).await;
    let done = sqlx::query("update geekofio.audit_entry set action = 'other' where sequence = $1")
        .bind(i64::try_from(from).unwrap())
        .execute(&fixture.owner)
        .await
        .unwrap();
    assert_eq!(done.rows_affected(), 1);
    let mut forged = fixture.log.clone();
    forged[from].action = "other".to_owned();
    rehash(&fixture.owner, &mut forged, from, None).await;
}

#[sqlx::test(migrations = false)]
async fn each_run_adds_the_new_head_and_touches_no_other(pool: PgPool) {
    let mut fixture = Fixture::new(pool).await;
    fixture.grow(3).await;
    let first = fixture.run(Mode::FirstRun).await.unwrap();
    assert_eq!(first, Outcome::Anchored(fixture.at(3)));
    let after_first = fixture.scratch.contents();
    assert_eq!(
        after_first[1..],
        [(
            "00000000000000000003.head".to_owned(),
            fixture.at(3).to_line().into_bytes()
        )]
    );

    let again = fixture.run(Mode::Ordinary).await.unwrap();
    assert_eq!(again, Outcome::Unchanged(fixture.at(3)));
    assert_eq!(fixture.scratch.contents(), after_first);

    fixture.grow(5).await;
    let second = fixture.run(Mode::Ordinary).await.unwrap();
    assert_eq!(second, Outcome::Anchored(fixture.at(5)));
    let after_second = fixture.scratch.contents();
    assert_eq!(after_second.len(), 3);
    assert_eq!(after_second[..2], after_first[..]);
    assert_eq!(after_second[2].1, fixture.at(5).to_line().into_bytes());
    assert_eq!(assert_sound(&fixture.owner).await, fixture.at(5));
    assert_eq!(count(&fixture.owner).await, 5);

    // The job's connection could not have written.
    let refused = sqlx::query("delete from geekofio.audit_entry")
        .execute(&fixture.reader)
        .await
        .unwrap_err();
    assert_eq!(code(&refused).as_deref(), Some("25006"));
}

#[sqlx::test(migrations = false)]
async fn the_auditor_role_is_enough(pool: PgPool) {
    let mut fixture = Fixture::new(pool).await;
    fixture.reader = session(&fixture.owner, AS_AUDITOR).await;
    fixture.grow(2).await;
    let done = fixture.run(Mode::FirstRun).await.unwrap();
    assert_eq!(done, Outcome::Anchored(fixture.at(2)));
    let refused = sqlx::query("delete from geekofio.audit_entry")
        .execute(&fixture.reader)
        .await
        .unwrap_err();
    assert_eq!(code(&refused).as_deref(), Some("42501"));
}

#[sqlx::test(migrations = false)]
async fn only_a_declared_first_run_trusts_an_unanchored_log(pool: PgPool) {
    let mut fixture = Fixture::new(pool).await;

    // An empty log anchors nothing.
    assert!(matches!(
        fixture.refusal(Mode::Ordinary).await,
        AnchorError::NoAnchors
    ));
    assert_eq!(
        fixture.run(Mode::FirstRun).await.unwrap(),
        Outcome::EmptyLog
    );
    assert_eq!(fixture.scratch.names(), [".lock"]);

    fixture.grow(2).await;
    assert!(matches!(
        fixture.refusal(Mode::Ordinary).await,
        AnchorError::NoAnchors
    ));
    assert_eq!(fixture.scratch.names(), [".lock"]);
    let first = fixture.run(Mode::FirstRun).await.unwrap();
    assert_eq!(first, Outcome::Anchored(fixture.at(2)));

    assert!(matches!(
        fixture.refusal(Mode::FirstRun).await,
        AnchorError::AlreadyAnchored
    ));
    fixture.grow(3).await;
    assert!(matches!(
        fixture.refusal(Mode::FirstRun).await,
        AnchorError::AlreadyAnchored
    ));
}

fn audit_error(error: AnchorError) -> AuditError {
    match error {
        AnchorError::Store(StoreError::Audit(found)) => found,
        other => panic!("{other:?}"),
    }
}

#[sqlx::test(migrations = false)]
async fn a_history_rewritten_after_the_oldest_head_is_refused(pool: PgPool) {
    let fixture = Fixture::anchored_twice(pool).await;
    // Entry 4 is past the first head and under the second.
    rewrite(&fixture, 4).await;
    assert_eq!(assert_sound(&fixture.owner).await.count, 8);
    assert_eq!(
        audit_error(fixture.refusal(Mode::Ordinary).await),
        AuditError::Rewritten { sequence: 5 }
    );
}

#[sqlx::test(migrations = false)]
async fn a_tail_cut_and_appended_again_is_refused(pool: PgPool) {
    let mut fixture = Fixture::anchored_twice(pool).await;
    owner_may_edit(&fixture.owner).await;
    run(
        &fixture.owner,
        "delete from geekofio.audit_entry where sequence >= 4",
    )
    .await;
    run(
        &fixture.owner,
        "alter table geekofio.audit_entry enable always trigger audit_entry_follows",
    )
    .await;
    assert_sound(&fixture.owner).await;
    assert_eq!(
        audit_error(fixture.refusal(Mode::Ordinary).await),
        AuditError::Truncated {
            sequence: 4,
            anchored: 6
        }
    );

    // Later times give the new entries other hashes.
    fixture.log.truncate(4);
    fixture.grow(10).await;
    assert_eq!(assert_sound(&fixture.owner).await.count, 10);
    assert_eq!(
        audit_error(fixture.refusal(Mode::Ordinary).await),
        AuditError::Rewritten { sequence: 5 }
    );
}

#[sqlx::test(migrations = false)]
async fn a_wiped_log_is_refused_in_either_mode(pool: PgPool) {
    let fixture = Fixture::anchored_twice(pool).await;
    owner_may_edit(&fixture.owner).await;
    run(&fixture.owner, "delete from geekofio.audit_entry").await;
    assert_eq!(assert_sound(&fixture.owner).await.count, 0);
    assert_eq!(
        audit_error(fixture.refusal(Mode::Ordinary).await),
        AuditError::Truncated {
            sequence: 0,
            anchored: 3
        }
    );
    assert!(matches!(
        fixture.refusal(Mode::FirstRun).await,
        AnchorError::AlreadyAnchored
    ));
}

#[sqlx::test(migrations = false)]
async fn a_damaged_store_stops_the_run(pool: PgPool) {
    let fixture = Fixture::anchored_twice(pool).await;
    let path = fixture.scratch.path().join("00000000000000000006.head");
    let good = fixture.at(6).to_line();

    for content in ["", "junk", &good[..50], &fixture.at(5).to_line()] {
        fs::write(&path, content).unwrap();
        for mode in [Mode::Ordinary, Mode::FirstRun] {
            let refused = fixture.refusal(mode).await;
            assert!(
                matches!(
                    refused,
                    AnchorError::Storage(
                        StorageError::Content { .. } | StorageError::Misnamed { .. }
                    )
                ),
                "{content:?}: {refused:?}"
            );
        }
    }
    fs::write(&path, &good).unwrap();

    for stray in ["00000000000000000007.head", "lost+found"] {
        fixture.scratch.write(stray, &good);
        let refused = fixture.refusal(Mode::Ordinary).await;
        assert!(
            matches!(refused, AnchorError::Storage(StorageError::Misnamed { .. })),
            "{stray}: {refused:?}"
        );
        fs::remove_file(fixture.scratch.path().join(stray)).unwrap();
    }

    let gone = Directory::new(fixture.scratch.path().join("unmounted"));
    for mode in [Mode::Ordinary, Mode::FirstRun] {
        let refused = anchor_once(&fixture.reader, &gone, mode).await;
        assert!(
            matches!(refused, Err(AnchorError::Storage(StorageError::Io { .. }))),
            "{refused:?}"
        );
    }

    // A head of no entries proves nothing.
    let empty = Head::of(None).unwrap().to_line();
    fixture.scratch.write("00000000000000000000.head", &empty);
    let refused = fixture.refusal(Mode::Ordinary).await;
    assert!(
        matches!(refused, AnchorError::Audit(AuditError::EmptyAnchor)),
        "{refused:?}"
    );
    fs::remove_file(fixture.scratch.path().join("00000000000000000000.head")).unwrap();

    let done = fixture.run(Mode::Ordinary).await.unwrap();
    assert_eq!(done, Outcome::Anchored(fixture.at(8)));
}

/// A directory that notes what it is asked to add, and can be told to fail.
struct Watched<'a> {
    inner: &'a Directory,
    added: Mutex<Vec<Head>>,
    fail: bool,
}

impl<'a> Watched<'a> {
    fn new(inner: &'a Directory, fail: bool) -> Self {
        Self {
            inner,
            added: Mutex::default(),
            fail,
        }
    }
}

impl AnchorStore for Watched<'_> {
    type Lock = DirectoryLock;

    async fn lock(&self) -> Result<DirectoryLock, StorageError> {
        self.inner.lock().await
    }

    fn recovered<'b>(&self, lock: &'b DirectoryLock) -> &'b [Head] {
        self.inner.recovered(lock)
    }

    async fn list(&self, lock: &DirectoryLock) -> Result<Vec<Head>, StorageError> {
        self.inner.list(lock).await
    }

    async fn add(&self, lock: &DirectoryLock, head: &Head) -> Result<(), StorageError> {
        self.added.lock().unwrap().push(*head);
        if self.fail {
            return Err(StorageError::Io {
                path: "watched".into(),
                source: io::Error::other("cannot sync"),
            });
        }
        self.inner.add(lock, head).await
    }
}

#[sqlx::test(migrations = false)]
async fn an_unchanged_head_is_reported_only_once_it_is_durable(pool: PgPool) {
    let mut fixture = Fixture::new(pool).await;
    fixture.grow(2).await;
    fixture.run(Mode::FirstRun).await.unwrap();

    let watched = Watched::new(&fixture.store, false);
    let done = anchor_once(&fixture.reader, &watched, Mode::Ordinary)
        .await
        .unwrap();
    assert_eq!(done.outcome, Outcome::Unchanged(fixture.at(2)));
    assert_eq!(*watched.added.lock().unwrap(), [fixture.at(2)]);

    let failing = Watched::new(&fixture.store, true);
    let refused = anchor_once(&fixture.reader, &failing, Mode::Ordinary).await;
    assert!(
        matches!(refused, Err(AnchorError::Storage(StorageError::Io { .. }))),
        "{refused:?}"
    );
}

/// Makes every later run stop at entry 1 of its check while the returned session holds
/// advisory lock 42.
async fn gate(fixture: &Fixture) -> PgPool {
    run(
        &fixture.owner,
        "create function public.wait_at(at bigint) returns boolean language plpgsql volatile
         as $$
         begin
             if at = 1 then
                 perform pg_advisory_xact_lock_shared(42);
             end if;
             return true;
         end $$;
         alter table geekofio.audit_entry enable row level security;
         create policy gate on geekofio.audit_entry for select
             using (public.wait_at(sequence))",
    )
    .await;
    session(&fixture.owner, "select 1").await
}

/// One run, held in the middle of its check while `meanwhile` happens.
async fn run_paused(
    fixture: &Fixture,
    holder: &PgPool,
    mode: Mode,
    meanwhile: impl Future<Output = ()>,
) -> Result<Outcome, AnchorError> {
    run(holder, "select pg_advisory_lock(42)").await;
    let during = async {
        let waiting = async {
            while !sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from pg_locks
                  where locktype = 'advisory' and objid = 42 and not granted
                    and database = (select oid from pg_database
                                     where datname = current_database()))",
            )
            .fetch_one(&fixture.owner)
            .await
            .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), waiting)
            .await
            .unwrap();
        meanwhile.await;
        run(holder, "select pg_advisory_unlock(42)").await;
    };
    let (done, ()) = tokio::join!(fixture.run(mode), during);
    done
}

#[sqlx::test(migrations = false)]
async fn a_run_that_overlaps_another_is_refused(pool: PgPool) {
    let mut fixture = Fixture::new(pool).await;
    fixture.grow(4).await;
    let holder = gate(&fixture).await;
    let other = session(&fixture.owner, READER).await;
    for (count, mode) in [(4, Mode::FirstRun), (7, Mode::Ordinary)] {
        fixture.grow(count).await;
        let second = async {
            // A run that got past the lock would stop at the gate, and never return.
            let run = anchor_once(&other, &fixture.store, mode);
            let refused = tokio::time::timeout(Duration::from_secs(30), run)
                .await
                .unwrap();
            assert!(
                matches!(
                    refused,
                    Err(AnchorError::Storage(StorageError::Busy { .. }))
                ),
                "{refused:?}"
            );
        };
        let first = run_paused(&fixture, &holder, mode, second).await;
        assert_eq!(first.unwrap(), Outcome::Anchored(fixture.at(count)));
    }
    assert_eq!(fixture.scratch.names().len(), 3);
}

/// The run stops in the middle of its check until the log has grown.
#[sqlx::test(migrations = false)]
async fn the_head_stored_is_the_one_that_was_checked(pool: PgPool) {
    let mut fixture = Fixture::new(pool).await;
    fixture.grow(3).await;
    let holder = gate(&fixture).await;

    // The owner is not subject to the policy, so this goes through.
    let grow = async {
        append(&fixture.owner).await;
    };
    let done = run_paused(&fixture, &holder, Mode::FirstRun, grow).await;

    assert_eq!(done.unwrap(), Outcome::Anchored(fixture.at(3)));
    assert_eq!(count(&fixture.owner).await, 4);
    assert_eq!(
        fixture.scratch.read("00000000000000000003.head"),
        fixture.at(3).to_line().into_bytes()
    );
    assert_eq!(
        fixture.scratch.names(),
        [".lock", "00000000000000000003.head"]
    );
}

#[sqlx::test(migrations = false)]
async fn a_recovered_head_is_reported(pool: PgPool) {
    let mut fixture = Fixture::new(pool).await;
    fixture.grow(3).await;
    fixture.run(Mode::FirstRun).await.unwrap();
    fixture.grow(8).await;
    fixture.leftover(fixture.at(5));

    let report = anchor_once(&fixture.reader, &fixture.store, Mode::Ordinary)
        .await
        .unwrap();
    assert_eq!(
        report,
        Report {
            outcome: Outcome::Anchored(fixture.at(8)),
            recovered: vec![fixture.at(5)],
        }
    );
}

#[sqlx::test(migrations = false)]
async fn a_failure_after_a_recovery_names_the_recovered_head(pool: PgPool) {
    let fixture = Fixture::anchored_twice(pool).await;
    let foreign = Head {
        count: 7,
        hash: [7; 32],
    };
    fixture.leftover(foreign);

    let refused = fixture.run(Mode::Ordinary).await.unwrap_err();
    assert!(
        refused.to_string().contains("heads of [7] entries"),
        "{refused}"
    );
    let AnchorError::AfterRecovery { recovered, source } = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(recovered, [foreign]);
    assert_eq!(audit_error(*source), AuditError::Rewritten { sequence: 6 });

    // The head is stored by now, so the next run has nothing to recover.
    assert_eq!(
        audit_error(fixture.refusal(Mode::Ordinary).await),
        AuditError::Rewritten { sequence: 6 }
    );
}
