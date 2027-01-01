#![allow(dead_code)]

pub mod any;
pub mod approval;
pub mod audit;
pub mod planted;

#[path = "../../../gateway/tests/common/charter.rs"]
pub mod charter;

pub use charter::charter_engine;

use std::time::{Duration, SystemTime};

use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid};
use geekofio_gateway::{ActionRequest, Decision, DenyReason};
use geekofio_store::StoreError;
use geekofio_store::lease::{self, LeaseReading};
use geekofio_store::stop::{ResumeError, StopId};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool};

pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);
pub const LAPSED: Decision = Decision::Deny(DenyReason::LeaseLapsed);

/// The charter's answer to a free-tier action by one agent under this lease.
pub fn decide(reading: &LeaseReading) -> Decision {
    let agent: EntityUid = r#"Geekofio::Agent::"a""#.parse().unwrap();
    let action: EntityUid = r#"Geekofio::Action::"readPublicPage""#.parse().unwrap();
    let page: EntityUid = r#"Geekofio::PublicPage::"page""#.parse().unwrap();
    let entities = Entities::from_json_value(
        json!([
            {
                "uid": { "type": "Geekofio::Agent", "id": "a" },
                "attrs": { "orchestrator": false },
                "parents": [],
            },
            {
                "uid": { "type": "Geekofio::PublicPage", "id": "page" },
                "attrs": {},
                "parents": [],
            },
        ]),
        None,
    )
    .unwrap();
    charter_engine().decide(&ActionRequest {
        chain: &[agent],
        action: &action,
        resource: &page,
        context: &Context::empty(),
        entities: &entities,
        now: reading.now,
        lease_expires_at: reading.expires_at,
    })
}

pub async fn migrate(pool: &PgPool) {
    geekofio_store::migrate(pool).await.unwrap();
}

pub async fn run(pool: &PgPool, sql: &'static str) {
    sqlx::raw_sql(sql).execute(pool).await.unwrap();
}

pub async fn check_in(pool: &PgPool, period: Duration) {
    lease::check_in(pool, period).await.unwrap();
}

/// A second pool on the same database whose sessions run `setup` first.
pub async fn session(pool: &PgPool, setup: &'static str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            Box::pin(async move {
                sqlx::raw_sql(setup).execute(connection).await?;
                Ok(())
            })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap()
}

/// The SQLSTATE of a database error.
pub fn code(error: &sqlx::Error) -> Option<String> {
    let code = error.as_database_error()?.code()?;
    Some(code.into_owned())
}

/// The SQLSTATE behind a reading the database refused to give.
pub fn reading_code(reading: &LeaseReading) -> Option<String> {
    match &reading.error {
        Some(StoreError::Database(error)) => code(error),
        _ => None,
    }
}

/// Makes a model reservation `age` old, which only the tables' owner can do.
pub async fn backdate(owner: &PgPool, reservation: i64, age: Duration) {
    let sql = format!(
        "alter table geekofio.model_reservation disable trigger model_reservation_is_final;
         update geekofio.model_reservation
            set reserved_at = pg_catalog.clock_timestamp() - interval '{} seconds'
          where id = {reservation};
         alter table geekofio.model_reservation enable always trigger model_reservation_is_final",
        age.as_secs()
    );
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(owner)
        .await
        .unwrap();
}

/// Whether two clocks on one machine, or a machine and its container, roughly agree.
pub fn near(a: SystemTime, b: SystemTime) -> bool {
    let gap = a.duration_since(b).unwrap_or_else(|error| error.duration());
    gap < Duration::from_secs(300)
}

/// Resumes as a steward who has just seen every stop.
pub async fn resume(pool: &PgPool, stop: StopId, reason: &str) -> Result<(), ResumeError> {
    let latest = geekofio_store::stop::latest(pool).await.ok().flatten();
    let seen = latest.map_or(0, |latest| latest.recorded);
    geekofio_store::stop::resume(pool, stop, seen, reason).await
}
