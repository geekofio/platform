//! What is checked before a process serves anything.

use std::path::Path;
use std::time::Duration;

use geekofio_connect::{self as connect, Role, Settings};
use geekofio_store::instance;
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgPool};

use crate::Server;
use crate::StartError;
use crate::auth::People;
use crate::route::Base;
use crate::stop::HOLDER_CONNECTIONS;

const SETTINGS: Settings = Settings {
    application: "geekofiod",
    connect_timeout: Duration::from_secs(10),
    lock_timeout: Duration::from_secs(5),
    statement_timeout: Duration::from_secs(20),
    idle_timeout: Duration::from_secs(3),
    // A connection that has gone silent must not keep its place in the pool.
    release_wait: Some(Duration::from_secs(2)),
};
const GATEWAY_CONNECTIONS: u32 = 8;

/// The roles a login of this server's must not reach beside its own.
const APART: [Role; 4] = [
    connect::GATEWAY,
    connect::ROLE_HOLDER,
    connect::STEWARD,
    connect::AUDITOR,
];

// `member` counts a membership that only inherits, which gives the privileges all the same.
const REACHES: &str = "
    select pg_catalog.pg_has_role(session_user, $1::pg_catalog.name, 'member')
";

impl From<connect::Error> for StartError {
    fn from(error: connect::Error) -> Self {
        Self::Refused(error.message().to_owned())
    }
}

/// A pool under `role`, whose login can become no other of the store's roles.
async fn pool(
    url: &str,
    roots: Option<&Path>,
    connections: u32,
    role: Role,
) -> Result<PgPool, StartError> {
    let (pool, _) = connect::open(url, roots, SETTINGS, connections, role, None).await?;
    for other in APART.iter().filter(|other| other.name != role.name) {
        let reaches: bool = sqlx::query_scalar(REACHES)
            .bind(other.name)
            .fetch_one(&pool)
            .await
            .map_err(|_| StartError::Refused("cannot tell what a login can become".to_owned()))?;
        if reaches {
            return Err(StartError::Refused(format!(
                "the login for {} can also become {}: give each role a login of its own",
                role.name, other.name
            )));
        }
    }
    Ok(pool)
}

async fn marked(gateway: &PgPool) -> Result<bool, StartError> {
    instance::is_test(gateway).await.map_err(|_| {
        StartError::Refused("cannot read the test mark: is the database migrated?".to_owned())
    })
}

/// A test instance's people are refused on any other store.
async fn test_only(gateway: &PgPool, people: Option<People>) -> Result<(), StartError> {
    if !marked(gateway).await? && people.is_some() {
        return Err(StartError::Refused(
            "the tokens of a test instance's people are refused: this store is not a test store"
                .to_owned(),
        ));
    }
    Ok(())
}

const RANDOM: &str = "
    select pg_catalog.hashtextextended(pg_catalog.gen_random_uuid()::pg_catalog.text, 0)
";
const LOCK: &str = "select pg_catalog.pg_advisory_lock($1)";
const UNLOCK: &str = "select pg_catalog.pg_advisory_unlock($1)";
const HELD_HERE: &str = "
    select exists (
        select from pg_catalog.pg_locks l
          join pg_catalog.pg_database d on d.oid operator(pg_catalog.=) l.database
         where d.datname operator(pg_catalog.=) pg_catalog.current_database()
           and l.locktype operator(pg_catalog.=) 'advisory'
           and l.objsubid operator(pg_catalog.=) 1
           and ((l.classid::pg_catalog.int8 operator(pg_catalog.<<) 32)
                    operator(pg_catalog.|) l.objid::pg_catalog.int8) operator(pg_catalog.=) $1)
";

/// Refuses logins that reach two databases, where a stop would be written to one and the mark
/// and the lease read from the other. A lock taken by one is seen by the other only if they
/// share a server's database.
async fn same_database(holder: &PgPool, gateway: &PgPool) -> Result<(), StartError> {
    let failed = |_| StartError::Refused("cannot compare the two logins' databases".to_owned());
    let mut held = holder.acquire().await.map_err(failed)?;
    let key: i64 = sqlx::query_scalar(RANDOM)
        .fetch_one(&mut *held)
        .await
        .map_err(failed)?;
    sqlx::query(LOCK)
        .bind(key)
        .execute(&mut *held)
        .await
        .map_err(failed)?;
    let seen: bool = sqlx::query_scalar(HELD_HERE)
        .bind(key)
        .fetch_one(gateway)
        .await
        .map_err(failed)?;
    sqlx::query(UNLOCK)
        .bind(key)
        .execute(&mut *held)
        .await
        .map_err(failed)?;
    if !seen {
        return Err(StartError::Refused(
            "the two logins do not reach the same database".to_owned(),
        ));
    }
    Ok(())
}

/// The server for the agents' base URL, which holds no login but the gateway's. It knows a
/// test instance's `people` only to tell them from a stranger.
pub async fn agents(
    gateway: &str,
    roots: Option<&Path>,
    people: Option<People>,
) -> Result<Server, StartError> {
    let gateway = pool(gateway, roots, GATEWAY_CONNECTIONS, connect::GATEWAY).await?;
    test_only(&gateway, people).await?;
    Ok(Server::new(Base::Agents, gateway, None, people))
}

/// The server for the people's base URL. `people` are a test instance's and are refused on any
/// other store.
pub async fn people(
    holder: &str,
    gateway: &str,
    roots: Option<&Path>,
    people: Option<People>,
) -> Result<Server, StartError> {
    let role = connect::ROLE_HOLDER;
    let holder = pool(holder, roots, HOLDER_CONNECTIONS, role).await?;
    let gateway = pool(gateway, roots, GATEWAY_CONNECTIONS, connect::GATEWAY).await?;
    same_database(&holder, &gateway).await?;
    test_only(&gateway, people).await?;
    Ok(Server::new(Base::People, gateway, Some(holder), people))
}

const HAS_SCHEMA: &str = "
    select exists (
        select from pg_catalog.pg_namespace n
         where n.nspname operator(pg_catalog.=) 'geekofio')
";

/// Creates a new store and marks it as a test instance's. `owner` is the URL of the database's
/// owner.
pub async fn migrate_test_instance(owner: &str, roots: Option<&Path>) -> Result<(), StartError> {
    let failed = |what: &str| StartError::Refused(format!("could not {what}"));
    let options = connect::options(owner, roots, SETTINGS.application)?;
    let mut probe = sqlx::PgConnection::connect_with(&options)
        .await
        .map_err(|_| failed("connect to the database"))?;
    let exists: bool = sqlx::query_scalar(HAS_SCHEMA)
        .fetch_one(&mut probe)
        .await
        .map_err(|_| failed("look for the schema"))?;
    let _ = probe.close().await;
    if exists {
        return Err(StartError::Refused(
            "this database already has a store: a test instance is marked only as its store is \
             created"
                .to_owned(),
        ));
    }
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with(options);
    geekofio_store::migrate(&pool)
        .await
        .map_err(|error| StartError::Refused(format!("could not create the store: {error}")))?;
    instance::mark(&pool)
        .await
        .map_err(|_| failed("mark the store"))?;
    pool.close().await;
    Ok(())
}
