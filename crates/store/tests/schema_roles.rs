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
    let mut transaction = geekofio_store::transaction(pool).await.unwrap();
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
    for role in [
        "geekofio_gateway",
        "geekofio_steward",
        "geekofio_auditor",
        "geekofio_role_holder",
    ] {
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
             grant geekofio_gateway to schema_both with set false;
             grant geekofio_steward to schema_both with inherit false, set true"
                .to_owned(),
            vec!["shared login | schema_both | unexpected".to_owned()],
        ),
        (
            "create role schema_both nologin;
             grant geekofio_gateway, geekofio_role_holder to schema_both"
                .to_owned(),
            vec!["shared login | schema_both as a role holder | unexpected".to_owned()],
        ),
        (
            "create role schema_one nologin; grant geekofio_role_holder to schema_one".to_owned(),
            Vec::new(),
        ),
        (
            "create role schema_person nologin;
             grant geekofio_steward, geekofio_role_holder to schema_person"
                .to_owned(),
            Vec::new(),
        ),
        (
            "create role schema_one nologin; grant geekofio_steward to schema_one".to_owned(),
            Vec::new(),
        ),
        // A superuser holds every role, and is trusted.
        (
            "create role schema_boss nologin superuser".to_owned(),
            Vec::new(),
        ),
        (
            "create role schema_other nologin;
             alter role schema_other in database template1 set session_replication_role = replica;
             alter role schema_other set work_mem = '8MB'"
                .to_owned(),
            Vec::new(),
        ),
        (
            "create role schema_other nologin;
             alter role schema_other set session_replication_role = replica"
                .to_owned(),
            vec![
                "setting | session_replication_role for schema_other in every database | \
                 unexpected"
                    .to_owned(),
            ],
        ),
        (
            "create role schema_other nologin;
             alter role schema_other set search_path = public, pg_catalog"
                .to_owned(),
            vec![
                "setting | search_path for schema_other in every database | unexpected".to_owned(),
            ],
        ),
        (
            "grant set on parameter session_replication_role to public".to_owned(),
            vec![
                "grant | SET on parameter session_replication_role to PUBLIC | unexpected"
                    .to_owned(),
            ],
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

#[sqlx::test(migrations = false)]
async fn a_migrator_that_is_not_a_superuser_may_hold_both_roles(pool: PgPool) {
    migrate(&pool).await;
    let found = found_after(
        &pool,
        "create role schema_migrator nologin;
         grant geekofio_gateway, geekofio_steward to schema_migrator;
         alter table geekofio_migrations._sqlx_migrations owner to schema_migrator",
    )
    .await;
    assert!(
        found.iter().all(|line| !line.starts_with("shared login")),
        "{found:?}"
    );
    assert!(found.contains(&"schema | geekofio | owner (migrator) -> postgres".to_owned()));
}

/// Handing the record to one of the three does not make it the migrator.
#[sqlx::test(migrations = false)]
async fn the_record_handed_to_the_gateway_is_named(pool: PgPool) {
    migrate(&pool).await;
    let found = found_after(
        &pool,
        "alter table geekofio_migrations._sqlx_migrations owner to geekofio_gateway",
    )
    .await;
    let named = "table | geekofio_migrations._sqlx_migrations | owner (migrator) -> \
                 geekofio_gateway";
    assert!(found.contains(&named.to_owned()), "{found:?}");
}
