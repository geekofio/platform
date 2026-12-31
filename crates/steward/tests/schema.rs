//! `schema check`, `show` and `fingerprint` against a real database, run as the auditor. The
//! store's tests name what each change to the database gives, and these what the tool says.

mod common;

use common::*;
use geekofio_steward::{DIFFERS, DONE, Output, Setup, UNTRUSTED, USAGE};
use geekofio_store::schema::{self, Inventory};
use geekofio_store::text::hex;
use sqlx::{AssertSqlSafe, PgPool};

async fn check(pool: &PgPool) -> Output {
    tool(pool, &["schema", "check"]).await
}

/// The check is clean, `tamper` is made as the owner, and this is what the check then lists.
async fn lists(pool: &PgPool, tamper: &str) -> String {
    let clean = done(pool, &["schema", "check"]).await;
    sqlx::raw_sql(AssertSqlSafe(tamper.to_owned()))
        .execute(pool)
        .await
        .unwrap();
    let output = check(pool).await;
    assert_eq!(output.code, DIFFERS, "{output:?}");
    assert!(
        output.err.contains("DIFFER from this release"),
        "{output:?}"
    );
    assert_ne!(output.out, clean);
    output.out
}

#[sqlx::test(migrations = false)]
async fn an_untouched_database_is_clean(pool: PgPool) {
    migrate(&pool).await;
    let shipped = hex(&Inventory::expected().unwrap().fingerprint());
    let clean = format!("the database's protections match this release, fingerprint {shipped}\n");
    assert_eq!(done(&pool, &["schema", "check"]).await, clean);

    let printed = done(&pool, &["schema", "fingerprint"]).await;
    assert_eq!(
        printed,
        format!("release  {shipped}  PostgreSQL 19\nlive     {shipped}  PostgreSQL 19\n")
    );
}

#[sqlx::test(migrations = false)]
async fn each_difference_is_said_under_its_kind(pool: PgPool) {
    migrate(&pool).await;
    let out = lists(
        &pool,
        "alter table geekofio.audit_entry disable trigger audit_entry_is_final;
         alter function geekofio.audit_entry_is_final() security definer;
         grant execute on function geekofio.audit_entry_is_final() to public;
         grant delete, truncate on geekofio.ledger_transaction to geekofio_gateway;
         create function public.audit_entry_follows() returns int language sql as 'select 1';
         drop index geekofio.audit_entry_one_pilot_end",
    )
    .await;
    assert_eq!(
        out,
        "function (1)\n\
         | function `geekofio.audit_entry_is_final()` is now security definer\n\
         grant (3)\n\
         | role `geekofio_gateway` can now DELETE from table `geekofio.ledger_transaction`\n\
         | PUBLIC can now EXECUTE function `geekofio.audit_entry_is_final()`\n\
         | role `geekofio_gateway` can now TRUNCATE table `geekofio.ledger_transaction`\n\
         index (1)\n\
         | index `geekofio.audit_entry_one_pilot_end` is missing\n\
         look-alike (1)\n\
         | an unexpected function `public.audit_entry_follows()` exists\n\
         trigger (1)\n\
         | trigger `audit_entry_is_final` on `geekofio.audit_entry` is disabled\n"
    );
    let output = check(&pool).await;
    assert!(output.err.contains("7 differences"), "{output:?}");

    let printed = done(&pool, &["schema", "fingerprint"]).await;
    let [release, live] = ["release  ", "live     "].map(|label| value(&printed, label));
    assert_ne!(release, live);
}

#[sqlx::test(migrations = false)]
async fn show_prints_the_live_inventory(pool: PgPool) {
    migrate(&pool).await;
    run(&pool, "create table geekofio.extra ()").await;
    let out = done(&pool, &["schema", "show"]).await;
    assert!(out.starts_with("postgresql 19\n| "), "{out}");
    assert!(
        out.contains("\n| table | geekofio.extra | owner | (migrator)\n"),
        "{out}"
    );
    let live = schema::inventory(&pool).await.unwrap();
    assert_eq!(out.lines().count(), live.items.len() + 1);
}

#[sqlx::test(migrations = false)]
async fn it_runs_as_the_auditor_and_writes_nothing(pool: PgPool) {
    migrate(&pool).await;
    // A session that stays the login is not the auditor, so nothing is read.
    let unchanged = Setup {
        assume_auditor: "select 1",
        ..Setup::default()
    };
    let output = tool_setup(unchanged, &pool, &["schema", "check"]).await;
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(
        output.err.contains("the session is not geekofio_auditor"),
        "{output:?}"
    );
    // The steward's step is not the one `schema` takes.
    let steward_broken = Setup {
        assume: "set role no_such_role",
        ..Setup::default()
    };
    let output = tool_setup(steward_broken, &pool, &["schema", "check"]).await;
    assert_eq!(output.code, DONE, "{output:?}");

    // Every table refuses a write by the auditor, and the sessions it opens are read only.
    let before = rows(&pool).await;
    let database = pool.connect_options().get_database().unwrap().to_owned();
    let read_only = format!("alter database \"{database}\" set default_transaction_read_only = on");
    sqlx::raw_sql(AssertSqlSafe(read_only))
        .execute(&pool)
        .await
        .unwrap();
    for line in ["check", "show", "fingerprint"] {
        done(&pool, &["schema", line]).await;
    }
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_check_that_cannot_run_is_not_a_difference(pool: PgPool) {
    migrate(&pool).await;
    let nowhere = "postgres://nobody:wrong@127.0.0.1:1/none";
    let output = tool_with("set role geekofio_steward", nowhere, &["schema", "check"]).await;
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert_eq!(output.out, "");

    let output = tool(&pool, &["schema"]).await;
    assert_eq!(output.code, USAGE, "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn the_help_says_what_a_clean_result_means(pool: PgPool) {
    for line in [&["schema", "--help"][..], &["schema", "check", "--help"]] {
        let out = done(&pool, line).await;
        let words = out.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            words.contains(
                "A clean result means the protections match the release at the moment of the \
                 check, and says nothing about data already changed."
            ),
            "{out}"
        );
    }
}
