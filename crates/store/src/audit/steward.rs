//! The entries for the steward's stops and resumes. The steward cannot write the log, so they
//! go in ahead of the gateway's next entry.

use std::time::SystemTime;

use geekofio_audit::Entry;
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid, RestrictedExpression};
use geekofio_gateway::{ActionRequest, Decision};
use sqlx::PgConnection;

use crate::StoreError;

// Every stop and resume the log has no entry for, in the order they happened. The uids are the
// ones `entry` writes, and the index `audit_entry_one_per_steward_act` names the actions.
const UNLOGGED: &str = r#"
    select act.stop_id, act.resumed,
           (pg_catalog.extract('epoch', act.at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8 as at_micros,
           act.words
      from (
          select s.id as stop_id, false as resumed, s.stopped_at as at, s.note as words
            from geekofio.steward_stop s
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"stopSystem"'
                        and e.resource operator(pg_catalog.=)
                            ('Geekofio::Stop::"' operator(pg_catalog.||)
                             s.id::pg_catalog.text operator(pg_catalog.||) '"'))
           union all
          select r.stop_id, true, r.resumed_at, r.reason
            from geekofio.steward_resume r
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"resumeSystem"'
                        and e.resource operator(pg_catalog.=)
                            ('Geekofio::Stop::"' operator(pg_catalog.||)
                             r.stop_id::pg_catalog.text operator(pg_catalog.||) '"'))
      ) act
     order by act.stop_id, act.resumed
"#;

#[derive(sqlx::FromRow)]
pub(super) struct Act {
    stop_id: i64,
    resumed: bool,
    at_micros: i64,
    words: Option<String>,
}

pub(super) async fn unlogged(transaction: &mut PgConnection) -> Result<Vec<Act>, StoreError> {
    Ok(sqlx::query_as(UNLOGGED)
        .fetch_all(&mut *transaction)
        .await?)
}

impl Act {
    /// The entry that records this act: no agent's chain, `allow`, and the steward's words.
    pub(super) fn entry(
        self,
        previous: Option<&Entry>,
        now: SystemTime,
    ) -> Result<Entry, StoreError> {
        let (action, words) = if self.resumed {
            (r#"Geekofio::Action::"resumeSystem""#, "reason")
        } else {
            (r#"Geekofio::Action::"stopSystem""#, "note")
        };
        let action: EntityUid = action.parse().map_err(|_| self.unreadable("action"))?;
        let resource: EntityUid = format!(r#"Geekofio::Stop::"{}""#, self.stop_id)
            .parse()
            .map_err(|_| self.unreadable("resource"))?;
        let mut record = vec![(
            "atMicros".to_owned(),
            RestrictedExpression::new_long(self.at_micros),
        )];
        if let Some(text) = &self.words {
            let text = RestrictedExpression::new_string(text.clone());
            record.push((words.to_owned(), text));
        }
        let context = Context::from_pairs(record).map_err(|_| self.unreadable("context"))?;
        let entities = Entities::empty();
        let request = ActionRequest {
            chain: &[],
            action: &action,
            resource: &resource,
            context: &context,
            entities: &entities,
            // An entry holds neither.
            now,
            lease_expires_at: now,
        };
        Ok(Entry::record(previous, now, &request, &Decision::Allow)?)
    }

    fn unreadable(&self, column: &'static str) -> StoreError {
        StoreError::Row {
            sequence: None,
            column,
        }
    }
}
