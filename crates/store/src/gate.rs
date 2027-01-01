//! Who holds up the writes of the lease and the stop record. A session that sits on a stop's
//! lock has every agent refused and leaves nothing in the log, so the locks say who it is.

use std::time::Duration;

use sqlx::PgPool;

use crate::StoreError;

/// A session that holds or waits for one of those locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// The name the session logged in with.
    pub login: Option<String>,
    pub process: Option<i32>,
    /// The lock that a stop takes, and otherwise the one that check-ins and resumes take.
    pub stop_lock: bool,
    /// How long it has waited, or none where it holds the lock. The database tells an ordinary
    /// role nothing of how long another's session has held one.
    pub waiting: Option<Duration>,
}

// A granted share lock is a look at the lock, gone at once.
const SESSIONS: &str = "
    select a.usename::pg_catalog.text, l.pid,
           l.relation operator(pg_catalog.=)
               'geekofio.steward_stopping'::pg_catalog.regclass::pg_catalog.oid,
           case when not l.granted then coalesce(
               (pg_catalog.extract('epoch', pg_catalog.clock_timestamp())
                   operator(pg_catalog.-) pg_catalog.extract('epoch', l.waitstart))
               operator(pg_catalog.*) 1000000::pg_catalog.numeric, 0)::pg_catalog.int8 end
      from pg_catalog.pg_locks l
      left join pg_catalog.pg_stat_activity a on a.pid operator(pg_catalog.=) l.pid
     where l.locktype operator(pg_catalog.=) 'relation'
       and l.database operator(pg_catalog.=) (
               select d.oid from pg_catalog.pg_database d
                where d.datname operator(pg_catalog.=) pg_catalog.current_database())
       and (l.relation operator(pg_catalog.=)
                'geekofio.steward_stopping'::pg_catalog.regclass::pg_catalog.oid
            or l.relation operator(pg_catalog.=)
                'geekofio.steward_gate'::pg_catalog.regclass::pg_catalog.oid)
       and (not l.granted
            or l.mode operator(pg_catalog.=) 'RowExclusiveLock'
            or l.mode operator(pg_catalog.=) 'ExclusiveLock')
       and l.pid is distinct from pg_catalog.pg_backend_pid()
     order by l.granted desc, l.pid
";

/// The other sessions that hold or wait, holders first.
pub async fn sessions(pool: &PgPool) -> Result<Vec<Session>, StoreError> {
    type Columns = (Option<String>, Option<i32>, bool, Option<i64>);
    let rows = sqlx::query_as::<_, Columns>(SESSIONS)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(login, process, stop_lock, waited)| Session {
            login,
            process,
            stop_lock,
            waiting: waited.map(|micros| Duration::from_micros(micros.unsigned_abs())),
        })
        .collect())
}
