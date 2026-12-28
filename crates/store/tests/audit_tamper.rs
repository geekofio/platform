//! What the owner of the database, who can do anything, cannot do unseen.

mod common;

use common::audit::case::{self, Case};
use common::audit::{append, assert_sound, request, try_append};
use common::{migrate, run};
use geekofio_audit::{AuditError, ContextValue, Entry, Head, Outcome, ReasonCode};
use geekofio_gateway::Decision;
use geekofio_gateway::cedar_policy::Context;
use geekofio_store::{StoreError, audit};
use sqlx::PgPool;

/// Allow, deny, allow, allow, with a copy to put back, and nothing left in the owner's way.
async fn tamperable_log(pool: &PgPool) -> Vec<Entry> {
    migrate(pool).await;
    let shut = case::engine("forbid(principal, action, resource);", case::PERMIT_ALL);
    let mut entries = vec![append(pool).await];
    let mut denied = Case::new(&["a"]);
    denied.context = Context::from_json_value(serde_json::json!({ "size": 1 }), None).unwrap();
    let decision = denied.decide(&shut);
    assert!(matches!(decision, Decision::Deny(_)));
    entries.push(
        audit::append(pool, &request(&denied), &decision)
            .await
            .unwrap(),
    );
    entries.push(append(pool).await);
    entries.push(append(pool).await);
    run(
        pool,
        "create table public.original as select * from geekofio.audit_entry;
         alter table geekofio.audit_entry disable trigger user",
    )
    .await;
    entries
}

async fn restore(pool: &PgPool, head: &Head) {
    run(
        pool,
        "delete from geekofio.audit_entry;
         insert into geekofio.audit_entry select * from public.original",
    )
    .await;
    audit::verify(pool, head).await.unwrap();
}

async fn execute(pool: &PgPool, sql: String) {
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(done.rows_affected(), 1);
}

/// What a forger who recomputes every hash from `from` on leaves behind.
async fn rehash(pool: &PgPool, forged: &mut [Entry], from: usize, keep: Option<&str>) {
    for index in from..forged.len() {
        let previous = forged[index - 1].hash;
        let entry = &mut forged[index];
        let altered = index == from;
        if !(altered && keep == Some("previous_hash")) {
            entry.previous_hash = previous;
        }
        if !(altered && keep == Some("hash")) {
            entry.hash = entry.computed_hash();
        }
        let done = sqlx::query(
            "update geekofio.audit_entry set previous_hash = $1, hash = $2 where sequence = $3",
        )
        .bind(entry.previous_hash.as_slice())
        .bind(entry.hash.as_slice())
        .bind(i64::try_from(entry.sequence).unwrap())
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(done.rows_affected(), 1);
    }
}

struct Alteration {
    column: &'static str,
    row: usize,
    set: &'static str,
    apply: fn(&mut Entry),
}

fn deny(entry: &mut Entry) -> (&mut ReasonCode, &mut String) {
    let Outcome::Deny { reason, detail } = &mut entry.outcome else {
        panic!("not a deny");
    };
    (reason, detail)
}

const ALTERATIONS: [Alteration; 11] = [
    Alteration {
        column: "sequence",
        row: 2,
        set: "sequence = 10",
        apply: |e| e.sequence = 10,
    },
    Alteration {
        column: "time_micros",
        row: 1,
        set: "time_micros = 5",
        apply: |e| e.time_micros = 5,
    },
    Alteration {
        column: "chain",
        row: 1,
        set: "chain = array['Agent::\"other\"']",
        apply: |e| e.chain = vec![r#"Agent::"other""#.to_owned()],
    },
    Alteration {
        column: "action",
        row: 1,
        set: "action = 'other'",
        apply: |e| e.action = "other".to_owned(),
    },
    Alteration {
        column: "resource",
        row: 1,
        set: "resource = 'other'",
        apply: |e| e.resource = "other".to_owned(),
    },
    Alteration {
        column: "context",
        row: 1,
        set: r#"context = '[[null,"record",1],["size","string","1"]]'"#,
        apply: |e| {
            e.context
                .insert("size".to_owned(), ContextValue::String("1".to_owned()));
        },
    },
    Alteration {
        column: "outcome",
        row: 2,
        set: "outcome = 'needs_approval'",
        apply: |e| e.outcome = Outcome::NeedsApproval,
    },
    Alteration {
        column: "reason",
        row: 1,
        set: "reason = 'empty_chain'",
        apply: |e| *deny(e).0 = ReasonCode::EmptyChain,
    },
    Alteration {
        column: "detail",
        row: 1,
        set: "detail = 'other'::bytea",
        apply: |e| *deny(e).1 = "other".to_owned(),
    },
    Alteration {
        column: "previous_hash",
        row: 2,
        set: "previous_hash = decode(repeat('ab', 32), 'hex')",
        apply: |e| e.previous_hash = [0xab; 32],
    },
    Alteration {
        column: "hash",
        row: 2,
        set: "hash = decode(repeat('ab', 32), 'hex')",
        apply: |e| e.hash = [0xab; 32],
    },
];

#[sqlx::test(migrations = false)]
async fn every_column_is_covered_with_and_without_recomputed_hashes(pool: PgPool) {
    let entries = tamperable_log(&pool).await;
    let head = assert_sound(&pool).await;

    let columns: Vec<String> = sqlx::query_scalar(
        "select attname::text from pg_attribute
          where attrelid = 'geekofio.audit_entry'::regclass and attnum > 0 order by attnum",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(columns, ALTERATIONS.map(|a| a.column));

    for Alteration {
        column,
        row,
        set,
        apply,
    } in ALTERATIONS
    {
        let sql = format!("update geekofio.audit_entry set {set} where sequence = {row}");
        execute(&pool, sql).await;
        let refused = audit::verify(&pool, &head).await;
        assert!(
            matches!(refused, Err(StoreError::Audit(_))),
            "{column}: {refused:?}"
        );

        let mut forged = entries.clone();
        apply(&mut forged[row]);
        rehash(&pool, &mut forged, row, Some(column)).await;
        let refused = audit::verify(&pool, &head).await;
        assert!(
            matches!(refused, Err(StoreError::Audit(_))),
            "{column}, recomputed: {refused:?}"
        );
        // Where the forgery is a consistent chain, only the head kept elsewhere shows it.
        let own = Head::of(forged.last()).unwrap();
        let against_itself = audit::verify(&pool, &own).await;
        let expected = match column {
            "sequence" => Some(AuditError::WrongSequence {
                sequence: 2,
                found: 3,
            }),
            "previous_hash" => Some(AuditError::BrokenLink { sequence: 2 }),
            "hash" => Some(AuditError::AlteredEntry { sequence: 2 }),
            _ => None,
        };
        match (against_itself, expected) {
            (Ok(()), None) => {
                assert!(
                    matches!(
                        refused,
                        Err(StoreError::Audit(AuditError::HeadMismatch { sequence: 3 }))
                    ),
                    "{column}: {refused:?}"
                );
            }
            (Err(StoreError::Audit(found)), Some(expected)) => assert_eq!(found, expected),
            other => panic!("{column}: {other:?}"),
        }

        restore(&pool, &head).await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_cut_tail_is_seen_only_against_the_head_kept_elsewhere(pool: PgPool) {
    let entries = tamperable_log(&pool).await;
    let head = assert_sound(&pool).await;

    run(&pool, "delete from geekofio.audit_entry where sequence = 3").await;

    let refused = audit::verify(&pool, &head).await;
    assert!(
        matches!(
            refused,
            Err(StoreError::Audit(AuditError::CountMismatch {
                expected: 4,
                found: 3,
                ..
            }))
        ),
        "{refused:?}"
    );
    let shorter = assert_sound(&pool).await;
    assert_eq!(shorter, Head::of(Some(&entries[2])).unwrap());

    run(&pool, "truncate geekofio.audit_entry").await;
    audit::verify(&pool, &head).await.unwrap_err();
    let empty = assert_sound(&pool).await;
    assert_eq!(empty, Head::of(None).unwrap());
    restore(&pool, &head).await;
    audit::verify(&pool, &empty).await.unwrap_err();
}

#[sqlx::test(migrations = false)]
async fn a_row_that_cannot_be_rebuilt_is_an_error_naming_it(pool: PgPool) {
    tamperable_log(&pool).await;
    let head = assert_sound(&pool).await;
    run(
        &pool,
        "do $$
         declare
             name text;
         begin
             alter table geekofio.audit_entry drop constraint audit_entry_pkey;
             for name in select conname from pg_constraint
                 where conrelid = 'geekofio.audit_entry'::regclass and contype = 'c'
             loop
                 execute format('alter table geekofio.audit_entry drop constraint %I', name);
             end loop;
             for name in select attname from pg_attribute
                 where attrelid = 'geekofio.audit_entry'::regclass and attnum > 0
             loop
                 execute format('alter table geekofio.audit_entry alter %I drop not null', name);
             end loop;
         end $$",
    )
    .await;

    let null = |column| (format!("{column} = null"), column);
    let mut cases: Vec<(String, &str)> = [
        "time_micros",
        "chain",
        "action",
        "resource",
        "context",
        "previous_hash",
        "hash",
    ]
    .map(null)
    .into();
    for (set, column) in [
        ("outcome = null", "outcome"),
        ("outcome = 'maybe'", "outcome"),
        ("outcome = 'allow'", "outcome"),
        ("reason = null", "outcome"),
        ("detail = null", "outcome"),
        ("reason = 'no_such_reason'", "reason"),
        ("detail = '\\xff'::bytea", "detail"),
        ("time_micros = -1", "time_micros"),
        ("chain = array[null]::text[]", "chain"),
        ("previous_hash = '\\x00'::bytea", "previous_hash"),
        ("hash = hash || '\\x00'::bytea", "hash"),
        (r#"context = '{}'"#, "context"),
        (r#"context = '[]'"#, "context"),
        (
            r#"context = '[[null,"record",1],["size","long",1.0]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",1],["size","long",9223372036854775808]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",1], ["size","long",1]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",2],["size","long",2],["size","long",1]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",1],["size","long",1],["x","long",2]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",2],["size","long",1]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",-1],["size","long",1]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",1],[null,"long",1]]'"#,
            "context",
        ),
        (
            r#"context = '[["a","record",1],["size","long",1]]'"#,
            "context",
        ),
        (r#"context = '[[null,"set",1],[null,"long",1]]'"#, "context"),
        (
            r#"context = '[[null,"record",1],["size","set",1],["x","long",1]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",1],["size","set",2],[null,"long",2],[null,"long",1]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",1],["size","long",true]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",1],["size","long",1,0]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",1],["size","long"]]'"#,
            "context",
        ),
        (
            r#"context = '[[null,"record",1],["size","other",1]]'"#,
            "context",
        ),
    ] {
        cases.push((set.to_owned(), column));
    }

    for (set, expected) in cases {
        let sql = format!("update geekofio.audit_entry set {set} where sequence = 1");
        execute(&pool, sql).await;
        let refused = audit::verify(&pool, &head).await;
        assert!(
            matches!(
                refused,
                Err(StoreError::Row { sequence: Some(1), column }) if column == expected
            ),
            "{set}: {refused:?}"
        );
        restore(&pool, &head).await;
    }

    for (set, expected) in [("sequence = -1", Some(-1)), ("sequence = null", None)] {
        let sql = format!("update geekofio.audit_entry set {set} where sequence = 1");
        execute(&pool, sql).await;
        let refused = audit::verify(&pool, &head).await;
        assert!(
            matches!(
                refused,
                Err(StoreError::Row { sequence, column: "sequence" }) if sequence == expected
            ),
            "{set}: {refused:?}"
        );
        restore(&pool, &head).await;
    }
}

#[sqlx::test(migrations = false)]
async fn nothing_is_built_or_anchored_on_an_altered_last_entry(pool: PgPool) {
    tamperable_log(&pool).await;
    let head = assert_sound(&pool).await;
    run(
        &pool,
        "update geekofio.audit_entry set action = 'other' where sequence = 3;
         alter table geekofio.audit_entry enable trigger user",
    )
    .await;

    let appended = try_append(&pool).await.map(|entry| entry.sequence);
    let anchored = audit::head(&pool).await.map(|head| head.count);
    for refused in [appended, anchored] {
        assert!(
            matches!(
                refused,
                Err(StoreError::Audit(AuditError::AlteredEntry { sequence: 3 }))
            ),
            "{refused:?}"
        );
    }
    run(
        &pool,
        "alter table geekofio.audit_entry disable trigger user",
    )
    .await;
    restore(&pool, &head).await;
}

#[sqlx::test(migrations = false)]
async fn a_log_with_a_hole_has_no_head(pool: PgPool) {
    tamperable_log(&pool).await;
    assert_sound(&pool).await;

    run(&pool, "delete from geekofio.audit_entry where sequence = 1").await;

    let refused = audit::head(&pool).await;
    assert!(
        matches!(
            refused,
            Err(StoreError::Row {
                sequence: Some(3),
                column: "sequence"
            })
        ),
        "{refused:?}"
    );
}
