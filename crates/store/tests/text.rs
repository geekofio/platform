//! Text is kept where it can be deleted, and its fingerprint needs the key that goes with it.

#[path = "common/ledger.rs"]
mod books;
mod common;

use books::{
    AS_GATEWAY, AS_STEWARD, CHECK_VIOLATION, NOT_NULL_VIOLATION, PERMISSION_DENIED, ok, refused,
};
use common::{code, migrate, run, session};
use geekofio_store::text::{self, Fingerprint, TextError, TextId};
use geekofio_store::{StoreError, transaction};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

const AS_AUDITOR: &str = "set role geekofio_auditor";
const RESTRICT_VIOLATION: &str = "23001";

async fn roles(pool: &PgPool) -> (PgPool, PgPool) {
    migrate(pool).await;
    (
        session(pool, AS_GATEWAY).await,
        session(pool, AS_STEWARD).await,
    )
}

async fn rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.kept_text")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn key_of(pool: &PgPool, id: TextId) -> Vec<u8> {
    sqlx::query_scalar("select key from geekofio.kept_text where id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// HMAC-SHA-256 from its definition, for a key no longer than one block.
fn hmac(key: &[u8], body: &[u8]) -> Fingerprint {
    let mut block = [0; 64];
    block[..key.len()].copy_from_slice(key);
    let inner = Sha256::new()
        .chain_update(block.map(|byte| byte ^ 0x36))
        .chain_update(body)
        .finalize();
    let outer = Sha256::new()
        .chain_update(block.map(|byte| byte ^ 0x5c))
        .chain_update(inner)
        .finalize();
    Fingerprint(outer.into())
}

#[sqlx::test(migrations = false)]
async fn the_same_text_kept_twice_has_two_keys_and_two_fingerprints(pool: PgPool) {
    let (gateway, _) = roles(&pool).await;

    let (first, one) = text::keep(&gateway, "stop").await.unwrap();
    let (second, two) = text::keep(&gateway, "stop").await.unwrap();

    assert_ne!(first, second);
    assert_ne!(one, two);
    for (id, fingerprint) in [(first, one), (second, two)] {
        let key = key_of(&pool, id).await;
        assert_eq!(key.len(), 32);
        assert_eq!(fingerprint, hmac(&key, b"stop"));
    }
}

#[sqlx::test(migrations = false)]
async fn a_text_is_read_and_matched_while_its_row_exists(pool: PgPool) {
    let (gateway, _) = roles(&pool).await;
    let (id, _) = text::keep(&gateway, "a note").await.unwrap();

    assert_eq!(
        text::read(&gateway, id).await.unwrap().as_deref(),
        Some("a note")
    );
    assert_eq!(
        text::matches(&gateway, id, "a note").await.unwrap(),
        Some(true)
    );
    for other in ["a nope", "a note ", ""] {
        assert_eq!(
            text::matches(&gateway, id, other).await.unwrap(),
            Some(false),
            "{other:?}"
        );
    }
}

#[sqlx::test(migrations = false)]
async fn a_deleted_text_is_gone_and_its_fingerprint_confirms_no_guess(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    let (id, fingerprint) = text::keep(&gateway, "yes").await.unwrap();
    let (other, _) = text::keep(&gateway, "no").await.unwrap();
    run(&pool, "create table public.copy (fingerprint bytea)").await;
    sqlx::query("insert into public.copy values ($1)")
        .bind(&fingerprint.0[..])
        .execute(&pool)
        .await
        .unwrap();

    assert!(text::delete(&steward, id).await.unwrap());
    assert!(!text::delete(&steward, id).await.unwrap());

    assert_eq!(text::read(&steward, id).await.unwrap(), None);
    assert_eq!(text::matches(&steward, id, "yes").await.unwrap(), None);
    assert_eq!(rows(&pool).await, 1);
    assert!(text::read(&steward, other).await.unwrap().is_some());
    let copy: Vec<u8> = sqlx::query_scalar("select fingerprint from public.copy")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(copy, fingerprint.0);
    // Neither the body alone, nor the body under a key that is left, gives it.
    assert_ne!(copy, Sha256::digest("yes").to_vec());
    assert_ne!(fingerprint, hmac(&[], b"yes"));
    assert_ne!(fingerprint, hmac(&key_of(&pool, other).await, b"yes"));
}

#[sqlx::test(migrations = false)]
async fn a_writer_supplies_the_body_and_nothing_else(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    for writer in [&gateway, &steward] {
        ok(writer, "insert into geekofio.kept_text (body) values ('x')").await;
        for (column, value) in [
            ("key", "decode(repeat('01', 32), 'hex')"),
            ("key", "null"),
            ("written_at", "now()"),
            ("by_steward", "false"),
        ] {
            let sql =
                format!("insert into geekofio.kept_text ({column}, body) values ({value}, 'x')");
            refused(writer, sql, PERMISSION_DENIED, None).await;
        }
        // `generated_always`, which the database raises before it looks at any grant.
        let id = "insert into geekofio.kept_text (id, body) values (7, 'x')";
        refused(writer, id, "428C9", None).await;
    }
    assert_eq!(rows(&pool).await, 2);
}

#[sqlx::test(migrations = false)]
async fn a_key_is_at_least_16_bytes(pool: PgPool) {
    migrate(&pool).await;
    let with =
        |key: String| format!("insert into geekofio.kept_text (key, body) values ({key}, 'x')");
    let of = |length: usize| with(format!("decode(repeat('01', {length}), 'hex')"));

    ok(&pool, of(16)).await;
    refused(&pool, of(15), CHECK_VIOLATION, Some("kept_text_key_length")).await;
    refused(&pool, with("null".to_owned()), NOT_NULL_VIOLATION, None).await;
    assert_eq!(rows(&pool).await, 1);
}

// Every default that draws a different key each time passes the other tests, a guessable one too.
#[sqlx::test(migrations = false)]
async fn a_key_is_two_random_uuids(pool: PgPool) {
    migrate(&pool).await;

    let default: String = sqlx::query_scalar(
        "select pg_get_expr(d.adbin, d.adrelid)
           from pg_attrdef d
           join pg_attribute a on a.attrelid = d.adrelid and a.attnum = d.adnum
          where d.adrelid = 'geekofio.kept_text'::regclass and a.attname = 'key'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    assert_eq!(
        default,
        "(uuid_send(gen_random_uuid()) || uuid_send(gen_random_uuid()))"
    );
}

#[sqlx::test(migrations = false)]
async fn analyze_keeps_no_sample_of_a_key_or_a_body(pool: PgPool) {
    let (gateway, _) = roles(&pool).await;
    for body in ["one", "two"] {
        text::keep(&gateway, body).await.unwrap();
    }
    run(&pool, "analyze geekofio.kept_text").await;

    let sampled: Vec<String> = sqlx::query_scalar(
        "select attname::text from pg_stats
          where schemaname = 'geekofio' and tablename = 'kept_text'
          order by 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();

    // The other columns show that `analyze` ran.
    assert_eq!(
        sampled,
        ["by_holder", "by_steward", "id", "written_at", "written_in"]
    );
}

#[sqlx::test(migrations = false)]
async fn a_body_is_at_most_4096_bytes(pool: PgPool) {
    let (gateway, _) = roles(&pool).await;

    // `é` is one character and two bytes.
    for body in ["a".repeat(4096), "é".repeat(2048), String::new()] {
        let (id, _) = text::keep(&gateway, &body).await.unwrap();
        assert_eq!(text::read(&gateway, id).await.unwrap(), Some(body));
    }
    for body in ["a".repeat(4097), format!("{}a", "é".repeat(2048))] {
        let kept = text::keep(&gateway, &body).await;
        assert!(matches!(kept, Err(TextError::TooLong)), "{kept:?}");
    }
    assert_eq!(rows(&pool).await, 3);
}

#[sqlx::test(migrations = false)]
async fn no_role_changes_a_row_and_the_gateway_deletes_none(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    let (id, _) = text::keep(&gateway, "x").await.unwrap();
    let auditor = session(&pool, AS_AUDITOR).await;
    let update = "update geekofio.kept_text set body = 'y'";
    let truncate = "truncate geekofio.kept_text";

    for role in [&gateway, &steward, &auditor] {
        for sql in [update, truncate] {
            refused(role, sql, PERMISSION_DENIED, None).await;
        }
    }
    let delete = text::delete(&gateway, id).await;
    assert!(
        matches!(&delete, Err(TextError::Database(e)) if code(e).as_deref() == Some(PERMISSION_DENIED)),
        "{delete:?}"
    );
    // Not the owner either, nor a replica session.
    let replica = session(&pool, "set session_replication_role = replica").await;
    for role in [&pool, &replica] {
        for sql in [update, truncate] {
            refused(role, sql, RESTRICT_VIOLATION, None).await;
        }
    }
    assert_eq!(text::read(&pool, id).await.unwrap().as_deref(), Some("x"));
    assert!(text::delete(&steward, id).await.unwrap());
}

#[sqlx::test(migrations = false)]
async fn the_auditor_reads_neither_body_nor_key(pool: PgPool) {
    let (gateway, _) = roles(&pool).await;
    let (id, _) = text::keep(&gateway, "x").await.unwrap();
    let auditor = session(&pool, AS_AUDITOR).await;

    for column in ["body", "key", "id"] {
        let sql = format!("select {column} from geekofio.kept_text");
        refused(&auditor, sql, PERMISSION_DENIED, None).await;
    }
    // A refusal is an error, never a text that is not there.
    let read = text::read(&auditor, id).await;
    assert!(matches!(read, Err(TextError::Database(_))), "{read:?}");
    let matched = text::matches(&auditor, id, "x").await;
    assert!(
        matches!(matched, Err(TextError::Database(_))),
        "{matched:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn the_gateway_does_not_read_what_the_steward_wrote(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    let (agents, _) = text::keep(&gateway, "a finding").await.unwrap();
    let (persons, _) = text::keep(&steward, "a note").await.unwrap();

    assert_eq!(text::read(&gateway, persons).await.unwrap(), None);
    assert_eq!(
        text::matches(&gateway, persons, "a note").await.unwrap(),
        None
    );
    assert!(text::read(&gateway, agents).await.unwrap().is_some());
    for id in [agents, persons] {
        assert!(text::read(&steward, id).await.unwrap().is_some());
    }
}

#[sqlx::test(migrations = false)]
async fn a_text_kept_in_a_transaction_goes_as_the_transaction_does(pool: PgPool) {
    let (gateway, _) = roles(&pool).await;

    let mut open = transaction(&gateway).await.unwrap();
    text::keep_in(&mut open, "dropped").await.unwrap();
    open.rollback().await.unwrap();
    assert_eq!(rows(&pool).await, 0);

    let mut open = transaction(&gateway).await.unwrap();
    let (id, fingerprint) = text::keep_in(&mut open, "kept").await.unwrap();
    open.commit().await.unwrap();
    assert_eq!(fingerprint, hmac(&key_of(&pool, id).await, b"kept"));
    assert_eq!(rows(&pool).await, 1);

    let mut open = transaction(&gateway).await.unwrap();
    let long = text::keep_in(&mut open, &"a".repeat(4097)).await;
    assert!(matches!(long, Err(TextError::TooLong)), "{long:?}");
    let commit = open.commit().await;
    assert!(matches!(commit, Err(StoreError::Spoiled)), "{commit:?}");
}

#[sqlx::test(migrations = false)]
async fn a_delete_kept_waiting_gives_up(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    let (id, _) = text::keep(&gateway, "x").await.unwrap();
    let mut held = pool.begin().await.unwrap();
    sqlx::query("select from geekofio.kept_text for update")
        .execute(&mut *held)
        .await
        .unwrap();

    let delete = text::delete(&steward, id).await;

    assert!(matches!(delete, Err(TextError::Busy)), "{delete:?}");
    held.rollback().await.unwrap();
    assert!(text::delete(&steward, id).await.unwrap());
}
