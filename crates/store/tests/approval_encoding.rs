//! One encoding of a request for the queue and the log, and one exact stored text for it.

mod common;

use std::collections::HashSet;
use std::time::SystemTime;

use common::approval::*;
use common::{DAY, migrate};
use geekofio_audit::{Entry, encode_request, record_context};
use geekofio_gateway::cedar_policy::Entities;
use geekofio_gateway::{ActionRequest, Decision};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, Claim, Pending, RequestId};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

fn logged(action: &Action) -> Entry {
    let entities = Entities::empty();
    let request = ActionRequest {
        chain: &action.chain,
        action: &action.action,
        resource: &action.resource,
        context: &action.context,
        entities: &entities,
        now: SystemTime::now(),
        lease_expires_at: SystemTime::now() + DAY,
    };
    Entry::record(None, SystemTime::now(), &request, &Decision::NeedsApproval).unwrap()
}

#[sqlx::test(migrations = false)]
async fn the_queue_and_the_log_hash_the_same_bytes_under_their_own_tags(pool: PgPool) {
    migrate(&pool).await;
    let action = publish();
    let id = file(&pool, &action).await;
    let digest = digest_of(&pool, id).await;
    let entry = logged(&action);

    let chain: Vec<String> = action.chain.iter().map(ToString::to_string).collect();
    let encode = |domain: &[u8]| {
        encode_request(
            domain,
            &chain,
            &action.action.to_string(),
            &action.resource.to_string(),
            &record_context(&action.context).unwrap(),
        )
    };
    let approval: [u8; 32] = Sha256::digest(encode(b"geekofio.approval.request.v2\0")).into();
    assert_eq!(digest, approval);

    let mut bytes = b"geekofio.audit.entry.v1\0".to_vec();
    bytes.extend(0_u64.to_be_bytes());
    bytes.extend(entry.time_micros.to_be_bytes());
    bytes.extend(encode(b""));
    bytes.push(1);
    bytes.extend([0; 32]);
    assert_eq!(<[u8; 32]>::from(Sha256::digest(bytes)), entry.hash);

    assert_ne!(digest, entry.hash);
}

/// `publish`, with `value` for its context.
fn with(value: Value) -> Action {
    Action {
        context: context(value),
        ..publish()
    }
}

fn chained(agents: &[&str]) -> Action {
    Action {
        chain: agents.iter().map(|id| uid("Agent", id)).collect(),
        ..publish()
    }
}

#[sqlx::test(migrations = false)]
async fn every_single_difference_changes_the_digest(pool: PgPool) {
    migrate(&pool).await;
    let owner = r#"Geekofio::Agent::"root""#;
    let date = r#"datetime("2026-01-01")"#;
    let values = [
        json!(owner),
        json!({ "__entity": { "type": "Geekofio::Agent", "id": "root" } }),
        json!(date),
        json!({ "__extn": { "fn": "datetime", "arg": "2026-01-01" } }),
        json!([]),
        json!({}),
        json!([1]),
        json!({ "a": 1 }),
        json!(1),
        json!(4_294_967_297_i64),
        json!("1"),
        json!(true),
    ];
    let mut actions = vec![
        chained(&["ab", "c"]),
        chained(&["a", "bc"]),
        chained(&["c", "ab"]),
        chained(&["ab", "d"]),
        chained(&["ab"]),
        Action {
            action: uid("Action", "writeTask"),
            ..publish()
        },
        Action {
            resource: uid("Export", "q4"),
            ..publish()
        },
        with(json!({})),
        with(json!({ "v": 1, "added": 1 })),
    ];
    actions.extend(values.map(|value| with(json!({ "v": value }))));

    let mut digests = HashSet::new();
    for action in &actions {
        let id = file(&pool, action).await;
        digests.insert(digest_of(&pool, id).await);
    }
    assert_eq!(digests.len(), actions.len());
}

const HONEST: &str = concat!(
    r#"[[null,"record",2],["a","long",1],["b","set",2],"#,
    r#"[null,"long",1],[null,"long",2]]"#
);

fn honest_action() -> Action {
    with(json!({ "a": 1, "b": [1, 2] }))
}

/// Files `honest_action` and then stores `text` as its context.
async fn stored_as(pool: &PgPool, text: &str) -> RequestId {
    let id = file(pool, &honest_action()).await;
    sqlx::query("update geekofio.approval_request set context = $2::json where id = $1")
        .bind(id.0)
        .bind(text)
        .execute(pool)
        .await
        .unwrap();
    id
}

/// A context holding `depth` sets, one inside another, as the writer puts it.
fn sets(depth: usize) -> String {
    let mut text = r#"[[null,"record",1],["a","set",1],"#.to_owned();
    text.push_str(&r#"[null,"set",1],"#.repeat(depth - 2));
    text.push_str(r#"[null,"set",0]]"#);
    text
}

#[sqlx::test(migrations = false)]
async fn only_the_writers_own_text_is_read(pool: PgPool) {
    migrate(&pool).await;
    let action = honest_action();
    let honest = stored_as(&pool, HONEST).await;

    let edits = [
        HONEST.replace(r#"["a","long",1],"#, r#"["a","long",1], "#),
        HONEST.replace(r#"["a","long",1]"#, r#"["c","long",1]"#),
        HONEST.replace(r#"[null,"long",2]"#, r#"[null,"long",1]"#),
        HONEST.replace(
            r#"[null,"long",1],[null,"long",2]"#,
            r#"[null,"long",2],[null,"long",1]"#,
        ),
        HONEST.replace(r#"["b","set",2]"#, r#"["a","set",2]"#),
        HONEST.replace(r#"["b","set",2]"#, r#"["b","set",1]"#),
        HONEST.replace(r#"["a","long",1]"#, r#"["a","long",1.0]"#),
        HONEST.replace(r#"["a","long",1]"#, r#"["a","number",1]"#),
        HONEST.replace(r#"["a","long",1]"#, r#"["\u0061","long",1]"#),
        r#"{"a":1,"b":[1,2]}"#.to_owned(),
        r#"[[null,"set",0]]"#.to_owned(),
        sets(33),
        sets(20_000),
    ];
    let mut forged = Vec::new();
    for text in &edits {
        assert_ne!(text, HONEST);
        forged.push(stored_as(&pool, text).await);
    }
    let last = file(&pool, &action).await;

    let pending = approval::pending(&pool).await.unwrap();
    assert_eq!(pending.len(), forged.len() + 2);
    let (Pending::Intact(first), Some(Pending::Intact(end))) = (&pending[0], pending.last()) else {
        panic!("{:?}, {:?}", pending[0], pending.last());
    };
    assert_eq!((first.id, end.id), (honest, last));
    let digest = first.digest;

    for ((row, &id), text) in pending[1..].iter().zip(&forged).zip(&edits) {
        assert!(
            matches!(row, Pending::Unreadable(found, StoreError::Altered) if *found == id),
            "{text:.200}: {row:?}"
        );
        let decided = approval::decide(&pool, id, true, &digest).await;
        assert!(matches!(decided, Err(StoreError::Altered)), "{decided:?}");
        // A decision that gets in by raw SQL claims nothing.
        sqlx::query(
            "insert into geekofio.approval_decision (request_id, approved, digest)
             select id, true, digest from geekofio.approval_request where id = $1",
        )
        .bind(id.0)
        .execute(&pool)
        .await
        .unwrap();
        let outcome = claim(&pool, id, &action).await;
        assert!(
            matches!(outcome, Claim::Unreadable(StoreError::Altered)),
            "{text:.200}: {outcome:?}"
        );
    }
    assert_eq!(uses(&pool).await, 0);

    for id in [honest, last] {
        approval::decide(&pool, id, true, &digest).await.unwrap();
        let outcome = claim(&pool, id, &action).await;
        assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_stored_context_32_deep_is_read(pool: PgPool) {
    migrate(&pool).await;
    stored_as(&pool, &sets(32)).await;

    let pending = approval::pending(&pool).await.unwrap();
    assert!(matches!(&pending[..], [Pending::Altered(_)]), "{pending:?}");
}

#[sqlx::test(migrations = false)]
async fn a_context_holding_a_nul_round_trips(pool: PgPool) {
    migrate(&pool).await;
    let action = with(json!({ "a\u{0}": "b\u{0}" }));
    let id = file(&pool, &action).await;
    assert_eq!(intact(&pool).await[0].context, r#"{"a\u{0}": "b\u{0}"}"#);
    answer(&pool, id, true).await;
    let outcome = claim(&pool, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
}
