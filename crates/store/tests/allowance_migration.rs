//! What migration 0030 asks of the database, and of the role that runs it.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use agent::*;
use books::*;
use common::any::{self, agents};
use common::{code, migrate, session};
use geekofio_store::schema::{self, Inventory};
use geekofio_store::{StoreError, ledger};
use sqlx::migrate::MigrateError;
use sqlx::{PgPool, Postgres, Transaction};

#[sqlx::test(migrations = false)]
async fn a_database_that_holds_a_budget_is_refused(pool: PgPool) {
    ok(&pool, "create schema geekofio_migrations").await;
    let mut before = sqlx::migrate!();
    before.dangerous_set_table_name("geekofio_migrations._sqlx_migrations");
    before.run_to(29, &pool).await.unwrap();
    any::seed(&pool).await;
    ok(&pool, root("boss", false, "now() + interval '1 day'")).await;
    let steward = session(&pool, AS_STEWARD).await;
    ledger::fund(&steward, &text("boss"), micros(1), "", None)
        .await
        .unwrap();

    let error = geekofio_store::migrate(&pool).await.unwrap_err();

    let StoreError::Migrate(MigrateError::ExecuteMigration(cause, 30)) = &error else {
        panic!("{error}");
    };
    // object_not_in_prerequisite_state
    assert_eq!(code(cause).as_deref(), Some("55000"), "{cause}");
    assert_eq!(
        cause.as_database_error().map(|e| e.message()),
        Some(
            "0030_allowances requires a geekofio.ledger_transaction with no budgets; recreate \
             the database"
        )
    );
}

/// A database that took a later migration before 0030 was shipped takes 0030 afterwards.
#[sqlx::test(migrations = false)]
async fn a_database_already_past_this_migration_takes_it(pool: PgPool) {
    ok(&pool, "create schema geekofio_migrations").await;
    let mut without = sqlx::migrate!();
    without.dangerous_set_table_name("geekofio_migrations._sqlx_migrations");
    let others = without.migrations.iter().filter(|one| one.version != 30);
    without.migrations = others.cloned().collect::<Vec<_>>().into();
    without.run(&pool).await.unwrap();

    migrate(&pool).await;

    let live = schema::inventory(&pool).await.unwrap();
    assert_eq!(Inventory::expected().unwrap().differences(&live), []);
}

/// A migrator need be no superuser and hold neither role, and the definer functions run as it.
#[sqlx::test(migrations = false)]
async fn allowances_need_no_role_of_their_owners(pool: PgPool) {
    let owned = Owned::migrate(&pool).await;
    any::seed(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    agents::create_root(&steward, &uid("boss"), false, tomorrow())
        .await
        .unwrap();
    join(&gateway, "boss", "lead").await;
    ledger::set_cap(&steward, micros(1000)).await.unwrap();
    ledger::set_allowance(&steward, &text("boss"), 100)
        .await
        .unwrap();
    ok(
        &gateway,
        format!(
            "insert into geekofio.agent_allowance (agent_id, monthly_micros)
             select id, 40 from geekofio.agent where uid = '{}'",
            text("lead")
        ),
    )
    .await;
    ok(
        &pool,
        "update geekofio.spending_total set rolled = '-infinity'",
    )
    .await;

    ledger::record_cost(&gateway, &text("lead"), micros(5), "")
        .await
        .unwrap();

    assert_eq!(held(&gateway, &text("boss")).await, 60);
    assert_eq!(held(&gateway, &text("lead")).await, 35);
    assert_balanced(&pool).await;

    owned.drop(&pool).await;
}

/// A database migrated by a role that is no superuser and holds neither login role.
struct Owned {
    role: String,
    migrator: PgPool,
}

impl Owned {
    async fn migrate(pool: &PgPool) -> Self {
        migrate(pool).await;
        let name = pool.connect_options().get_database().unwrap().to_owned();
        let mut role = format!("owner_{}", name.trim_start_matches('_'));
        role.truncate(60);
        // A run that failed leaves its role behind.
        ok(
            pool,
            format!(
                "drop schema geekofio, geekofio_migrations cascade;
                 drop role if exists {role};
                 create role {role} nologin;
                 grant create on database \"{name}\" to {role}"
            ),
        )
        .await;
        let migrator = session(pool, format!("set role {role}").leak()).await;
        migrate(&migrator).await;
        Self { role, migrator }
    }

    async fn drop(self, pool: &PgPool) {
        self.migrator.close().await;
        let role = self.role;
        ok(
            pool,
            format!("drop owned by {role} cascade; drop role {role}"),
        )
        .await;
    }
}

/// `boss` under a cap of 1000, and the owner's insert of an allowance of 100 for it.
async fn an_owners_insert(pool: &PgPool) -> String {
    any::seed(pool).await;
    let steward = session(pool, AS_STEWARD).await;
    agents::create_root(&steward, &uid("boss"), false, tomorrow())
        .await
        .unwrap();
    ledger::set_cap(&steward, micros(1000)).await.unwrap();
    format!(
        "insert into geekofio.agent_allowance (agent_id, monthly_micros)
         select id, 100 from geekofio.agent where uid = '{}'",
        text("boss")
    )
}

async fn holding(pool: &PgPool, sql: &'static str) -> Transaction<'static, Postgres> {
    let mut held = pool.begin().await.unwrap();
    sqlx::query(sql).execute(&mut *held).await.unwrap();
    held
}

/// An owner that holds neither role takes no lock ahead of its insert, so the trigger after it
/// has to take the month's total before any account.
#[sqlx::test(migrations = false)]
async fn an_owners_allowance_takes_the_months_total_before_any_account(pool: PgPool) {
    let owned = Owned::migrate(&pool).await;
    let set = an_owners_insert(&pool).await;
    let mut total = holding(&pool, "select from geekofio.spending_total for update").await;

    let look = async {
        until_blocked(&pool).await;
        let sql = format!(
            "select from geekofio.ledger_account where id = {} for update nowait",
            id(&text("boss"))
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *total)
            .await
            .expect("an account is held while the month's total is waited for");
        total.commit().await.unwrap();
    };
    tokio::join!(ok(&owned.migrator, set), look);

    assert_eq!(held(&pool, &text("boss")).await, 100);
    owned.drop(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn an_owners_allowance_takes_the_registry_before_the_months_total(pool: PgPool) {
    let owned = Owned::migrate(&pool).await;
    let set = an_owners_insert(&pool).await;
    let mut registry = holding(
        &pool,
        "select pg_advisory_xact_lock(hashtextextended('geekofio.agent', 0))",
    )
    .await;

    let look = async {
        until_blocked(&pool).await;
        sqlx::query("select from geekofio.spending_total for update nowait")
            .execute(&mut *registry)
            .await
            .expect("the month's total is held while the registry is waited for");
        registry.commit().await.unwrap();
    };
    tokio::join!(ok(&owned.migrator, set), look);

    assert_eq!(held(&pool, &text("boss")).await, 100);
    owned.drop(&pool).await;
}
