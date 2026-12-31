//! The committed inventory of this release's protections, and that a database made by its
//! migrations matches it for every role that may take it.

mod common;

use std::fs;

use common::{migrate, run, session};
use geekofio_store::schema::{self, Inventory, SchemaError};
use sqlx::PgPool;

/// Set to rewrite the file instead of checking it.
const WRITE: &str = "GEEKOFIO_WRITE_EXPECTED_SCHEMA";
const FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/expected-schema.txt");

#[sqlx::test(migrations = false)]
async fn the_committed_inventory_is_what_the_migrations_make(pool: PgPool) {
    migrate(&pool).await;
    let live = schema::inventory(&pool).await.unwrap();
    if std::env::var_os(WRITE).is_some() {
        fs::write(FILE, live.text()).unwrap();
        return;
    }
    let committed = fs::read_to_string(FILE).unwrap();
    let shipped = Inventory::expected().unwrap();
    assert_eq!(
        shipped.differences(&live),
        [],
        "the file is stale: run this test with {WRITE}=1 and commit what it writes"
    );
    assert_eq!(live.text(), committed, "stale: run with {WRITE}=1");
    assert_eq!(shipped.fingerprint(), live.fingerprint());
}

#[sqlx::test(migrations = false)]
async fn every_role_reads_the_same_inventory(pool: PgPool) {
    migrate(&pool).await;
    let shipped = Inventory::expected().unwrap();
    for role in [
        "set role geekofio_auditor",
        "set role geekofio_gateway",
        "set role geekofio_steward",
        // Settings that change how the server writes a definition back.
        "set search_path = geekofio, public; set quote_all_identifiers = on;
         set datestyle = 'German'; set timezone = 'Asia/Tokyo'",
    ] {
        let reader = session(&pool, role).await;
        assert_eq!(
            schema::check(&reader, &shipped).await.unwrap(),
            [],
            "{role}"
        );
    }
}

#[sqlx::test(migrations = false)]
async fn a_look_alike_on_the_readers_path_does_not_answer_for_the_catalogs(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "create function public.pg_get_triggerdef(oid) returns text language sql as
           $$ select 'forged'::text $$;
         create temporary table pg_trigger (tgrelid oid)",
    )
    .await;
    let reader = session(&pool, "set search_path = public, pg_catalog").await;
    let found = schema::inventory(&reader).await.unwrap();
    assert!(!found.text().contains("forged"));
    assert!(found.items.iter().any(|item| item.kind == "trigger"));
}

#[sqlx::test(migrations = false)]
async fn taking_the_inventory_leaves_the_session_as_it_was(pool: PgPool) {
    migrate(&pool).await;
    let reader = session(&pool, "set search_path = geekofio").await;
    let mut connection = reader.acquire().await.unwrap();
    schema::inventory_on(&mut connection).await.unwrap();
    let path: String = sqlx::query_scalar("select pg_catalog.current_setting('search_path')")
        .fetch_one(&mut *connection)
        .await
        .unwrap();
    assert_eq!(path, "geekofio");
    sqlx::query("create table left_writable (x int)")
        .execute(&mut *connection)
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_server_of_another_major_version_is_not_compared(pool: PgPool) {
    migrate(&pool).await;
    let shipped = Inventory::expected().unwrap();
    let other = Inventory {
        major: shipped.major - 1,
        ..shipped.clone()
    };
    let error = schema::check(&pool, &other).await.unwrap_err();
    assert!(
        matches!(error, SchemaError::Version { expected, live }
            if expected == shipped.major - 1 && live == shipped.major),
        "{error}"
    );
    assert_eq!(schema::check(&pool, &shipped).await.unwrap(), []);
}

#[sqlx::test(migrations = false)]
async fn an_unmigrated_database_differs(pool: PgPool) {
    let shipped = Inventory::expected().unwrap();
    let found = schema::check(&pool, &shipped).await.unwrap();
    assert!(found.len() > 100, "{}", found.len());
}
