//! An append that cannot be trusted to have happened is an error, and leaves nothing behind.

mod common;

use std::time::Duration;

use common::audit::{
    AS_GATEWAY, AS_STEWARD, append, assert_sound, count, database_code, sessions, try_append,
};
use common::{migrate, run, session};
use geekofio_audit::Head;
use geekofio_store::{StoreError, audit};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

const PERMISSION_DENIED: &str = "42501";
const UNDEFINED_TABLE: &str = "42P01";

const EMPTY: Head = Head {
    count: 0,
    hash: [0; 32],
};

/// What `append`, `head` and `verify` each say.
async fn all_three(pool: &PgPool) -> [Result<(), StoreError>; 3] {
    [
        try_append(pool).await.map(drop),
        audit::head(pool).await.map(drop),
        audit::verify(pool, &EMPTY).await,
    ]
}

#[sqlx::test(migrations = false)]
async fn an_unreachable_database_is_an_error(pool: PgPool) {
    let nowhere = pool.connect_options().as_ref().clone().port(1);
    let unreachable = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy_with(nowhere);

    for result in all_three(&unreachable).await {
        assert!(
            matches!(
                result,
                Err(StoreError::Database(
                    sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut
                ))
            ),
            "{result:?}"
        );
    }
}

#[sqlx::test(migrations = false)]
async fn a_missing_table_is_an_error(pool: PgPool) {
    for result in all_three(&pool).await {
        assert_eq!(database_code(&result), UNDEFINED_TABLE);
    }

    migrate(&pool).await;
    for result in all_three(&pool).await.into_iter().take(2) {
        result.unwrap();
    }
    run(&pool, "drop table geekofio.audit_entry").await;
    for result in all_three(&pool).await {
        assert_eq!(database_code(&result), UNDEFINED_TABLE);
    }
}

#[sqlx::test(migrations = false)]
async fn a_missing_permission_is_an_error(pool: PgPool) {
    migrate(&pool).await;
    let stranger = session(&pool, "set role pg_monitor").await;
    for result in all_three(&stranger).await {
        assert_eq!(database_code(&result), PERMISSION_DENIED);
    }

    let steward = session(&pool, AS_STEWARD).await;
    assert_eq!(
        database_code(&try_append(&steward).await),
        PERMISSION_DENIED
    );
    audit::verify(&steward, &EMPTY).await.unwrap();

    let gateway = session(&pool, AS_GATEWAY).await;
    append(&gateway).await;
    run(
        &pool,
        "revoke insert on geekofio.audit_entry from geekofio_gateway",
    )
    .await;
    assert_eq!(
        database_code(&try_append(&gateway).await),
        PERMISSION_DENIED
    );
    assert_eq!(assert_sound(&gateway).await.count, 1);
}

/// Each of these makes the database accept the statements and not keep the entry as sent.
#[sqlx::test(migrations = false)]
async fn a_write_the_database_does_not_keep_is_an_error(pool: PgPool) {
    migrate(&pool).await;
    append(&pool).await;
    let head = assert_sound(&pool).await;

    run(
        &pool,
        "create function public.swallow() returns trigger language plpgsql as
           $$ begin return null; end $$;
         create trigger z before insert on geekofio.audit_entry
           for each row execute function public.swallow()",
    )
    .await;
    let swallowed = try_append(&pool).await;
    assert!(
        matches!(
            swallowed,
            Err(StoreError::Database(sqlx::Error::RowNotFound))
        ),
        "{swallowed:?}"
    );

    run(
        &pool,
        "create or replace function public.swallow() returns trigger language plpgsql as
           $$ begin new.action := 'other'; return new; end $$",
    )
    .await;
    let changed = try_append(&pool).await;
    assert!(
        matches!(changed, Err(StoreError::NotStored { sequence: 1 })),
        "{changed:?}"
    );

    // Fails at the commit, after the insert has answered.
    run(
        &pool,
        "drop trigger z on geekofio.audit_entry;
         create or replace function public.swallow() returns trigger language plpgsql as
           $$ begin raise exception 'no commit'; end $$;
         create constraint trigger z after insert on geekofio.audit_entry
           deferrable initially deferred
           for each row execute function public.swallow()",
    )
    .await;
    assert_eq!(database_code(&try_append(&pool).await), "P0001");

    assert_eq!(count(&pool).await, 1);
    audit::verify(&pool, &head).await.unwrap();
    run(&pool, "drop trigger z on geekofio.audit_entry").await;
    assert_eq!(append(&pool).await.sequence, 1);
}

#[sqlx::test(migrations = false)]
async fn a_commit_waits_for_the_disk(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "create table public.seen (setting text);
         create function public.note() returns trigger language plpgsql as
           $$ begin
                insert into public.seen values (current_setting('synchronous_commit'));
                return null;
              end $$;
         create trigger note after insert on geekofio.audit_entry
           for each row execute function public.note()",
    )
    .await;

    for setting in [
        "set synchronous_commit = off",
        "set synchronous_commit = local",
        "set synchronous_commit = remote_write",
        "set synchronous_commit = remote_apply",
    ] {
        append(&session(&pool, setting).await).await;
    }

    let seen: Vec<String> = sqlx::query_scalar("select setting from public.seen")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(seen, ["on", "on", "on", "remote_apply"]);
}

#[sqlx::test(migrations = false)]
async fn concurrent_appends_all_succeed_in_one_chain(pool: PgPool) {
    migrate(&pool).await;
    // The strictest default a role or database can be given.
    let gateway = sessions(
        &pool,
        8,
        "set role geekofio_gateway;
         set default_transaction_isolation = serializable",
    )
    .await;

    for round in 1..=5 {
        let writers: Vec<_> = (0..8)
            .map(|_| {
                let gateway = gateway.clone();
                tokio::spawn(async move {
                    let mut sequences = Vec::new();
                    for _ in 0..10 {
                        sequences.push(try_append(&gateway).await.unwrap().sequence);
                    }
                    sequences
                })
            })
            .collect();
        let mut taken = Vec::new();
        for writer in writers {
            taken.extend(writer.await.unwrap());
        }
        taken.sort_unstable();
        assert_eq!(taken, (round * 80 - 80..round * 80).collect::<Vec<_>>());
        assert_eq!(assert_sound(&pool).await.count, round * 80);
    }
}

#[sqlx::test(migrations = false)]
async fn an_entry_is_stamped_after_the_appends_ahead_of_it(pool: PgPool) {
    migrate(&pool).await;
    // Preparing and connecting happen before the lock is taken.
    let gateway = session(&pool, AS_GATEWAY).await;
    append(&gateway).await;

    let mut holder = pool.begin().await.unwrap();
    sqlx::query("select pg_advisory_xact_lock(7450479463790048372)")
        .execute(&mut *holder)
        .await
        .unwrap();
    let release = async {
        let released: i64 = sqlx::query_scalar(
            "select (extract(epoch from clock_timestamp()) * 1000000)::int8 from pg_sleep(2)",
        )
        .fetch_one(&mut *holder)
        .await
        .unwrap();
        holder.commit().await.unwrap();
        released
    };
    let (entry, released) = tokio::join!(try_append(&gateway), release);

    assert!(entry.unwrap().time_micros >= u64::try_from(released).unwrap());
    assert_sound(&pool).await;
}

/// The lock other appends queue on, and a row another writer has not committed.
const HOLDS: [&str; 2] = [
    "select pg_advisory_xact_lock(7450479463790048372)",
    "insert into geekofio.audit_entry
        (sequence, time_micros, chain, action, resource, context, outcome, previous_hash, hash)
     values (1, 1, '{}', 'a', 'r', '[[null,\"record\",0]]', 'allow',
             (select hash from geekofio.audit_entry), decode(repeat('01', 32), 'hex'))",
];

#[sqlx::test(migrations = false)]
async fn an_append_does_not_wait_for_ever(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let lock_timeout = || {
        sqlx::query_scalar::<_, String>("select current_setting('lock_timeout')")
            .fetch_one(&gateway)
    };
    let before = lock_timeout().await.unwrap();
    append(&gateway).await;

    for hold in HOLDS {
        let mut holder = pool.begin().await.unwrap();
        sqlx::query(hold).execute(&mut *holder).await.unwrap();

        let refused = tokio::time::timeout(Duration::from_secs(30), try_append(&gateway))
            .await
            .expect(hold);

        assert!(matches!(refused, Err(StoreError::Busy)), "{refused:?}");
        holder.rollback().await.unwrap();
        assert_eq!(assert_sound(&pool).await.count, 1);
    }
    assert_eq!(append(&gateway).await.sequence, 1);
    // The limit ends with the append's own transaction.
    assert_eq!(lock_timeout().await.unwrap(), before);
}
