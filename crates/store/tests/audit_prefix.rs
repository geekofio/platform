//! A head taken earlier, checked against the log as it stands.

mod common;

use std::time::Duration;

use common::audit::{
    AS_GATEWAY, AS_STEWARD, append, assert_sound, count, rehash, sessions, try_append,
};
use common::{migrate, run, session};
use geekofio_audit::{Anchor, AuditError, Entry, Head};
use geekofio_store::{StoreError, audit};
use sqlx::PgPool;

/// More than two pages of 256.
const LONG: usize = 600;

async fn grow(pool: &PgPool, log: &mut Vec<Entry>, to: usize) {
    while log.len() < to {
        log.push(append(pool).await);
    }
}

fn at(log: &[Entry], count: usize) -> Head {
    Head::of(log[..count].last()).unwrap()
}

fn anchor(head: Head) -> Anchor {
    Anchor::new(head).unwrap()
}

async fn owner_may_edit(pool: &PgPool) {
    run(
        pool,
        "alter table geekofio.audit_entry disable trigger user",
    )
    .await;
}

async fn owner_is_done(pool: &PgPool) {
    run(
        pool,
        "alter table geekofio.audit_entry enable always trigger audit_entry_follows;
         alter table geekofio.audit_entry enable always trigger audit_entry_is_final",
    )
    .await;
}

fn assert_rewritten(result: &Result<Head, StoreError>, at: u64) {
    assert!(
        matches!(
            result,
            Err(StoreError::Audit(AuditError::Rewritten { sequence })) if *sequence == at
        ),
        "{result:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn every_older_head_is_a_prefix_of_the_log(pool: PgPool) {
    migrate(&pool).await;
    let empty = audit::head(&pool).await.unwrap();
    let never = Anchor::never_anchored();
    assert_eq!(audit::verify_from(&pool, &never).await.unwrap(), empty);

    let mut log = Vec::new();
    let mut taken = vec![never];
    for count in [1, 3, 7, 12] {
        grow(&pool, &mut log, count).await;
        taken.push(anchor(audit::head(&pool).await.unwrap()));
    }
    grow(&pool, &mut log, 15).await;
    let current = assert_sound(&pool).await;

    for setup in [AS_GATEWAY, AS_STEWARD] {
        let reader = session(&pool, setup).await;
        for anchored in &taken {
            let head = audit::verify_from(&reader, anchored).await.unwrap();
            assert_eq!(head, current, "{setup}, {anchored:?}");
        }
    }
}

#[sqlx::test(migrations = false)]
async fn a_log_longer_than_a_page_is_read_to_its_end(pool: PgPool) {
    migrate(&pool).await;
    let mut log = Vec::new();
    grow(&pool, &mut log, LONG).await;
    let current = assert_sound(&pool).await;
    for count in [0, 255, 256, 257, 512, 513, LONG] {
        let anchored = match count {
            0 => Anchor::never_anchored(),
            _ => anchor(at(&log, count)),
        };
        let head = audit::verify_from(&pool, &anchored).await.unwrap();
        assert_eq!(head, current, "{count}");
    }
    // A log that ends where a page does.
    owner_may_edit(&pool).await;
    run(
        &pool,
        "delete from geekofio.audit_entry where sequence >= 512",
    )
    .await;
    let head = audit::verify_from(&pool, &anchor(at(&log, 3)))
        .await
        .unwrap();
    assert_eq!(head, at(&log, 512));

    // Damage on a later page is found.
    run(
        &pool,
        "update geekofio.audit_entry set action = 'other' where sequence = 500",
    )
    .await;
    let refused = audit::verify_from(&pool, &anchor(at(&log, 3))).await;
    assert!(
        matches!(
            refused,
            Err(StoreError::Audit(AuditError::AlteredEntry {
                sequence: 500
            }))
        ),
        "{refused:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_rewritten_history_passes_every_check_but_the_older_head(pool: PgPool) {
    migrate(&pool).await;
    let mut log = Vec::new();
    grow(&pool, &mut log, 6).await;
    let anchored = audit::head(&pool).await.unwrap();
    grow(&pool, &mut log, 9).await;
    let current = assert_sound(&pool).await;
    assert_eq!(
        audit::verify_from(&pool, &anchor(anchored)).await.unwrap(),
        current
    );

    owner_may_edit(&pool).await;
    let done = sqlx::query("update geekofio.audit_entry set action = 'other' where sequence = 2")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(done.rows_affected(), 1);
    let mut forged = log.clone();
    forged[2].action = "other".to_owned();
    rehash(&pool, &mut forged, 2, None).await;
    owner_is_done(&pool).await;

    let own = assert_sound(&pool).await;
    assert_eq!(own.count, 9);
    assert_ne!(own, current);
    assert_rewritten(&audit::verify_from(&pool, &anchor(anchored)).await, 5);
}

#[sqlx::test(migrations = false)]
async fn a_tail_cut_and_appended_again_does_not_match_the_older_head(pool: PgPool) {
    migrate(&pool).await;
    let mut log = Vec::new();
    grow(&pool, &mut log, 5).await;
    let before_the_cut = audit::head(&pool).await.unwrap();
    grow(&pool, &mut log, 8).await;
    let anchored = audit::head(&pool).await.unwrap();

    owner_may_edit(&pool).await;
    run(
        &pool,
        "delete from geekofio.audit_entry where sequence >= 5",
    )
    .await;
    owner_is_done(&pool).await;
    let refused = audit::verify_from(&pool, &anchor(anchored)).await;
    assert!(
        matches!(
            refused,
            Err(StoreError::Audit(AuditError::Truncated {
                sequence: 5,
                anchored: 8
            }))
        ),
        "{refused:?}"
    );

    // Later times give the new entries other hashes.
    for _ in 5..12 {
        append(&pool).await;
    }
    let own = assert_sound(&pool).await;
    assert_eq!(own.count, 12);
    let head = audit::verify_from(&pool, &anchor(before_the_cut))
        .await
        .unwrap();
    assert_eq!(head, own);
    assert_rewritten(&audit::verify_from(&pool, &anchor(anchored)).await, 7);
}

#[sqlx::test(migrations = false)]
async fn every_one_of_several_heads_is_checked(pool: PgPool) {
    migrate(&pool).await;
    let mut log = Vec::new();
    grow(&pool, &mut log, 6).await;
    let first = anchor(at(&log, 2));
    let middle = anchor(at(&log, 4));
    let last = anchor(at(&log, 6));
    let current = assert_sound(&pool).await;
    assert_eq!(
        audit::verify_from_all(&pool, &[first, middle, last])
            .await
            .unwrap(),
        current
    );

    // A head of another log, between two of this one.
    let foreign = anchor(Head {
        count: 4,
        hash: [7; 32],
    });
    let refused = audit::verify_from_all(&pool, &[first, foreign, last]).await;
    assert_rewritten(&refused, 3);
    let refused = audit::verify_from_all(&pool, &[]).await;
    assert!(
        matches!(refused, Err(StoreError::Audit(AuditError::NoAnchor))),
        "{refused:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_row_that_cannot_be_read_back_is_never_passed_over(pool: PgPool) {
    migrate(&pool).await;
    let mut log = Vec::new();
    grow(&pool, &mut log, 3).await;
    let anchored = assert_sound(&pool).await;
    owner_may_edit(&pool).await;
    run(
        &pool,
        "alter table geekofio.audit_entry drop constraint audit_entry_pkey;
         alter table geekofio.audit_entry alter sequence drop not null;
         create table public.original as select * from geekofio.audit_entry",
    )
    .await;

    for (change, expected) in [
        (
            "update geekofio.audit_entry set time_micros = -1 where sequence = 1",
            None,
        ),
        (
            "insert into geekofio.audit_entry select * from public.original where sequence = 2",
            Some(AuditError::WrongSequence {
                sequence: 3,
                found: 2,
            }),
        ),
    ] {
        run(&pool, "alter table geekofio.audit_entry drop constraint if exists audit_entry_time_after_1970").await;
        run(&pool, change).await;
        let refused = audit::verify_from(&pool, &anchor(anchored)).await;
        match (&refused, expected) {
            (Err(StoreError::Audit(found)), Some(expected)) => assert_eq!(*found, expected),
            (
                Err(StoreError::Row {
                    sequence: Some(1),
                    column: "time_micros",
                }),
                None,
            ) => {}
            _ => panic!("{change}: {refused:?}"),
        }
        run(
            &pool,
            "delete from geekofio.audit_entry;
             insert into geekofio.audit_entry select * from public.original",
        )
        .await;
        assert_eq!(
            audit::verify_from(&pool, &anchor(anchored)).await.unwrap(),
            anchored
        );
    }

    // Rows that sort before the first entry and after the last one.
    for (sequence, expected) in [("-1", Some(-1)), ("null", None)] {
        let change = format!(
            "insert into geekofio.audit_entry
             select * from public.original where sequence = 0;
             update geekofio.audit_entry set sequence = {sequence}
              where ctid = (select max(ctid) from geekofio.audit_entry)"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(change))
            .execute(&pool)
            .await
            .unwrap();
        let refused = audit::verify_from(&pool, &anchor(anchored)).await;
        assert!(
            matches!(
                refused,
                Err(StoreError::Row { sequence, column: "sequence" }) if sequence == expected
            ),
            "{sequence}: {refused:?}"
        );
        run(
            &pool,
            "delete from geekofio.audit_entry;
             insert into geekofio.audit_entry select * from public.original",
        )
        .await;
    }
}

/// The reader stops at entry 300, on the second page, until the lock is let go.
#[sqlx::test(migrations = false)]
async fn entries_appended_during_a_check_are_not_part_of_it(pool: PgPool) {
    migrate(&pool).await;
    let mut log = Vec::new();
    grow(&pool, &mut log, LONG).await;
    let anchored = at(&log, 3);
    let before = assert_sound(&pool).await;
    run(
        &pool,
        "create function public.wait_at(at bigint) returns boolean language plpgsql volatile
         as $$
         begin
             if at = 300 then
                 perform pg_advisory_xact_lock_shared(42);
             end if;
             return true;
         end $$;
         alter table geekofio.audit_entry enable row level security;
         create policy gate on geekofio.audit_entry for select
             using (public.wait_at(sequence))",
    )
    .await;

    let holder = sessions(&pool, 1, "select 1").await;
    run(&holder, "select pg_advisory_lock(42)").await;
    let reader = session(&pool, AS_GATEWAY).await;
    let check = tokio::spawn(async move { audit::verify_from(&reader, &anchor(anchored)).await });

    let waiting = async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists(select 1 from pg_locks
                  where locktype = 'advisory' and objid = 42 and not granted
                    and database = (select oid from pg_database
                                     where datname = current_database()))",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            assert!(!check.is_finished(), "the check never stopped at the lock");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), waiting)
        .await
        .unwrap();

    // The owner is not subject to the policy, so appends go through.
    for _ in 0..300 {
        try_append(&pool).await.unwrap();
    }
    assert_eq!(count(&pool).await, LONG as i64 + 300);
    run(&holder, "select pg_advisory_unlock(42)").await;

    assert_eq!(check.await.unwrap().unwrap(), before);
}
