//! What a check of the schema finds, one line a difference.

#![allow(dead_code, unused_macros)]

use geekofio_store::schema::{self, Change, Difference, Inventory};
use sqlx::{AssertSqlSafe, PgPool};

use crate::common::{migrate, session};

pub fn shipped() -> Inventory {
    Inventory::expected().unwrap()
}

fn line(difference: &Difference) -> String {
    let Difference {
        kind,
        object,
        change,
    } = difference;
    let change = match change {
        Change::Missing => "missing".to_owned(),
        Change::Unexpected => "unexpected".to_owned(),
        Change::Property {
            property,
            shipped,
            live,
        } => {
            let or_none = |value: &Option<String>| value.clone().unwrap_or("none".to_owned());
            // A source is a hash, which the case cannot foretell.
            if property == "source" {
                "source changed".to_owned()
            } else {
                format!("{property} {} -> {}", or_none(shipped), or_none(live))
            }
        }
    };
    format!("{kind} | {object} | {change}")
}

pub fn lines(differences: &[Difference]) -> Vec<String> {
    differences.iter().map(line).collect()
}

/// Runs `sql` as the owner, with `{database}` standing for the test's database.
pub async fn owner(pool: &PgPool, sql: &str) {
    let database = pool.connect_options().get_database().unwrap().to_owned();
    let sql = sql.replace("{database}", &database);
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
}

/// A clean database is tampered with, and the auditor's check finds exactly `expected`.
pub async fn finds(pool: PgPool, tamper: &str, expected: &[&str]) {
    migrate(&pool).await;
    let auditor = session(&pool, "set role geekofio_auditor").await;
    assert_eq!(schema::check(&auditor, &shipped()).await.unwrap(), []);
    owner(&pool, tamper).await;
    let found = schema::check(&auditor, &shipped()).await.unwrap();
    assert_eq!(lines(&found), expected);
}

/// What `tamper` changes where `before` has made something the release does not ship.
pub async fn changes(pool: PgPool, before: &str, tamper: &str) -> Vec<String> {
    migrate(&pool).await;
    owner(&pool, before).await;
    let first = schema::inventory(&pool).await.unwrap();
    owner(&pool, tamper).await;
    lines(&first.differences(&schema::inventory(&pool).await.unwrap()))
}

macro_rules! case {
    ($name:ident, $tamper:expr, [$($expected:expr),+ $(,)?]) => {
        #[sqlx::test(migrations = false)]
        async fn $name(pool: PgPool) {
            inventory::finds(pool, $tamper, &[$($expected),+]).await;
        }
    };
}
