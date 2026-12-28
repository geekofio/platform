#![allow(dead_code, unused_imports)]

#[path = "../../../store/tests/common/mod.rs"]
pub mod store;

use std::ffi::OsString;

use geekofio_steward::{DONE, Output, REFUSED, Setup, UNTRUSTED, run_with};
use sqlx::{AssertSqlSafe, PgPool};
pub use store::{check_in, migrate, run, session};

pub const ASSUME: &str = "set role geekofio_steward";

/// The test's database, as `DATABASE_URL`'s login reaches it.
pub fn url(pool: &PgPool) -> String {
    let base = std::env::var("DATABASE_URL").unwrap();
    let server = &base[..base.rfind('/').unwrap()];
    let database = pool.connect_options().get_database().unwrap().to_owned();
    format!("{server}/{database}")
}

/// `url` with another login.
pub fn url_as(pool: &PgPool, login: &str, password: &str) -> String {
    let url = url(pool);
    let (scheme, rest) = url.split_once("://").unwrap();
    let (_, address) = rest.rsplit_once('@').unwrap();
    format!("{scheme}://{login}:{password}@{address}")
}

pub fn args(line: &[&str]) -> Vec<OsString> {
    std::iter::once("geekofio-steward")
        .chain(line.iter().copied())
        .map(OsString::from)
        .collect()
}

pub async fn tool_setup(setup: Setup, pool: &PgPool, line: &[&str]) -> Output {
    run_with(setup, args(line), Some(url(pool).into())).await
}

pub async fn tool_with(assume: &'static str, url: &str, line: &[&str]) -> Output {
    let setup = Setup {
        assume,
        ..Setup::default()
    };
    run_with(setup, args(line), Some(url.into())).await
}

pub async fn tool(pool: &PgPool, line: &[&str]) -> Output {
    geekofio_steward::run(args(line), Some(url(pool).into())).await
}

/// The command succeeds, and this is what it printed.
pub async fn done(pool: &PgPool, line: &[&str]) -> String {
    let output = tool(pool, line).await;
    assert_eq!((output.code, output.err.as_str()), (DONE, ""), "{output:?}");
    output.out
}

/// The command is refused with a message that holds `why`.
pub async fn refused(pool: &PgPool, line: &[&str], why: &str) -> Output {
    let output = tool(pool, line).await;
    assert_eq!(output.code, REFUSED, "{output:?}");
    assert!(output.err.contains(why), "{why:?} not in {output:?}");
    output
}

pub async fn untrusted(pool: &PgPool, line: &[&str], why: &str) -> Output {
    let output = tool(pool, line).await;
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(output.err.contains(why), "{why:?} not in {output:?}");
    output
}

/// How many rows each of the store's tables holds.
pub async fn rows(pool: &PgPool) -> Vec<(String, i64)> {
    let tables: Vec<String> = sqlx::query_scalar(
        "select tablename::text from pg_tables where schemaname = 'geekofio' order by 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(tables.len() >= 8, "{tables:?}");
    let mut rows = Vec::new();
    for table in tables {
        let sql = format!("select count(*) from geekofio.{table}");
        let count = sqlx::query_scalar(AssertSqlSafe(sql))
            .fetch_one(pool)
            .await
            .unwrap();
        rows.push((table, count));
    }
    rows
}

/// The rest of the first line that starts with `label`.
pub fn value<'a>(out: &'a str, label: &str) -> &'a str {
    out.lines()
        .find_map(|line| line.strip_prefix(label))
        .unwrap_or_else(|| panic!("no {label:?} in {out}"))
}

/// Takes the steward's right to read `table` away as a write to `written` commits, so that
/// reading it back fails.
pub async fn blind_after(owner: &PgPool, written: &str, table: &str) {
    let sql = format!(
        "create function public.blind() returns trigger language plpgsql security definer as
           $$ begin revoke select on geekofio.{table} from geekofio_steward; return null; end $$;
         create trigger blind after insert on geekofio.{written}
           for each row execute function public.blind()"
    );
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(owner)
        .await
        .unwrap();
}

/// The write was made and said to be, though reading it back failed.
pub fn assert_written_unconfirmed(output: &Output) {
    assert_eq!(output.code, DONE, "{output:?}");
    assert!(output.err.starts_with("THE WRITE WAS MADE."), "{output:?}");
    assert!(output.err.contains("permission denied"), "{output:?}");
}

/// A trigger that runs `body` ahead of each insert into `table`.
pub async fn plant(owner: &PgPool, table: &str, body: &str) {
    let sql = format!(
        "create function public.planted_{table}() returns trigger language plpgsql as
           $$ begin {body} end $$;
         create trigger planted before insert on geekofio.{table}
           for each row execute function public.planted_{table}()"
    );
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(owner)
        .await
        .unwrap();
}
