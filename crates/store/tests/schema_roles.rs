//! Changes to the roles, which every database on the cluster shares. Each stays inside a
//! transaction that never commits, so no other test sees it, and one test makes them in turn.

mod common;

#[path = "common/schema.rs"]
mod inventory;

use common::migrate;
use geekofio_store::schema;
use inventory::{lines, shipped};
use sqlx::{AssertSqlSafe, PgPool};

/// What the auditor finds once `change` is made.
async fn found_after(pool: &PgPool, change: &str) -> Vec<String> {
    let mut transaction = pool.begin().await.unwrap();
    let sql = format!("{change}; set local role geekofio_auditor");
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(&mut *transaction)
        .await
        .unwrap();
    let live = schema::inventory_on(&mut transaction).await.unwrap();
    transaction.rollback().await.unwrap();
    lines(&shipped().differences(&live))
}

#[sqlx::test(migrations = false)]
async fn a_role_that_can_do_more_is_found(pool: PgPool) {
    migrate(&pool).await;
    assert_eq!(found_after(&pool, "select 1").await, Vec::<String>::new());

    let mut cases = Vec::new();
    for role in ["geekofio_gateway", "geekofio_steward", "geekofio_auditor"] {
        for (attribute, property) in [
            ("login", "login no -> yes"),
            ("superuser", "superuser no -> yes"),
            ("bypassrls", "bypassrls no -> yes"),
            ("createrole", "createrole no -> yes"),
            ("createdb", "createdb no -> yes"),
            ("replication", "replication no -> yes"),
            ("noinherit", "inherit yes -> no"),
        ] {
            cases.push((
                format!("alter role {role} {attribute}"),
                vec![format!("role | {role} | {property}")],
            ));
        }
    }
    cases.extend([
        (
            "grant geekofio_steward to geekofio_gateway".to_owned(),
            vec!["membership | geekofio_gateway in geekofio_steward | unexpected".to_owned()],
        ),
        (
            "grant pg_write_all_data to geekofio_auditor".to_owned(),
            vec!["membership | geekofio_auditor in pg_write_all_data | unexpected".to_owned()],
        ),
        (
            "create role schema_both nologin;
             grant geekofio_gateway to schema_both;
             grant geekofio_steward to schema_both with inherit false, set true"
                .to_owned(),
            vec!["shared login | schema_both | unexpected".to_owned()],
        ),
        (
            "create role schema_one nologin; grant geekofio_steward to schema_one".to_owned(),
            Vec::new(),
        ),
        (
            "alter role geekofio_gateway set work_mem = '8MB'".to_owned(),
            vec![
                "setting | work_mem for geekofio_gateway in every database | unexpected".to_owned(),
            ],
        ),
        (
            "grant set on parameter session_replication_role to geekofio_gateway".to_owned(),
            vec![
                "grant | SET on parameter session_replication_role to geekofio_gateway | \
                 unexpected"
                    .to_owned(),
            ],
        ),
    ]);
    for (change, expected) in cases {
        assert_eq!(found_after(&pool, &change).await, expected, "{change}");
    }
}
