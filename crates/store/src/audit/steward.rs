//! The entries for the steward's stops, resumes and end of the pilot. The steward cannot write
//! the log, so they go in ahead of the gateway's next entry.

use std::time::SystemTime;

use geekofio_audit::Entry;
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid, RestrictedExpression};
use geekofio_gateway::{ActionRequest, Decision};
use sqlx::PgConnection;

use crate::StoreError;
use crate::text::Fingerprint;
use crate::time::from_micros;

// Every act of the steward's the log has no entry for: the stops and resumes in the order they
// happened, then the end of the pilot. The uids are the ones `entry` writes, and the indexes
// `audit_entry_one_per_steward_act` and `audit_entry_one_pilot_end` name the actions.
const UNLOGGED: &str = r#"
    select act.kind, act.stop_id,
           (pg_catalog.extract('epoch', act.at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8 as at_micros,
           act.fingerprint, act.sound
      from (
          select 'stop'::pg_catalog.text as kind, s.id as stop_id, s.stopped_at as at,
                 s.fingerprint, true as sound
            from geekofio.steward_stop s
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"stopSystem"'
                        and e.resource operator(pg_catalog.=)
                            ('Geekofio::Stop::"' operator(pg_catalog.||)
                             s.id::pg_catalog.text operator(pg_catalog.||) '"'))
           union all
          select 'resume'::pg_catalog.text, r.stop_id, r.resumed_at, r.fingerprint, true
            from geekofio.steward_resume r
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"resumeSystem"'
                        and e.resource operator(pg_catalog.=)
                            ('Geekofio::Stop::"' operator(pg_catalog.||)
                             r.stop_id::pg_catalog.text operator(pg_catalog.||) '"'))
           union all
          select 'pilotEnd'::pg_catalog.text, null::pg_catalog.int8, p.ended_at,
                 null::pg_catalog.bytea,
                 p.legal_entity_exists and p.insured and p.may_lawfully_employ
                     and p.results_published
            from geekofio.pilot_end p
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"endPilot"'
                        and e.outcome operator(pg_catalog.=) 'allow'
                        and pg_catalog.cardinality(e.chain) operator(pg_catalog.=) 0)
      ) act
     order by act.stop_id nulls last, act.kind operator(pg_catalog.=) 'resume'
"#;

#[derive(sqlx::FromRow)]
pub(super) struct Act {
    kind: String,
    stop_id: Option<i64>,
    at_micros: i64,
    fingerprint: Option<Vec<u8>>,
    sound: Option<bool>,
}

pub(super) async fn unlogged(transaction: &mut PgConnection) -> Result<Vec<Act>, StoreError> {
    Ok(sqlx::query_as(UNLOGGED)
        .fetch_all(&mut *transaction)
        .await?)
}

impl Act {
    /// The entry that records this act: no agent's chain, `allow`, and the fingerprint of the
    /// steward's words, never the words.
    pub(super) fn entry(
        self,
        previous: Option<&Entry>,
        now: SystemTime,
    ) -> Result<Entry, StoreError> {
        // Only the pilot's record can be unsound, and the log never takes one back.
        if self.sound != Some(true) {
            return Err(StoreError::PilotRecord);
        }
        let stop = |id: Option<i64>| {
            let id = id.ok_or_else(|| self.unreadable("resource"))?;
            Ok::<_, StoreError>(format!(r#"Geekofio::Stop::"{id}""#))
        };
        let (action, resource, name) = match self.kind.as_str() {
            "stop" => (
                r#"Geekofio::Action::"stopSystem""#,
                stop(self.stop_id)?,
                "noteFingerprint",
            ),
            "resume" => (
                r#"Geekofio::Action::"resumeSystem""#,
                stop(self.stop_id)?,
                "reasonFingerprint",
            ),
            "pilotEnd" => {
                // The reader rejects a time it cannot hold.
                from_micros(self.at_micros).ok_or(StoreError::Time)?;
                (
                    r#"Geekofio::Action::"endPilot""#,
                    r#"Geekofio::Pilot::"pilot""#.to_owned(),
                    "",
                )
            }
            _ => return Err(self.unreadable("action")),
        };
        let action: EntityUid = action.parse().map_err(|_| self.unreadable("action"))?;
        let resource: EntityUid = resource.parse().map_err(|_| self.unreadable("resource"))?;
        let mut record = vec![(
            "atMicros".to_owned(),
            RestrictedExpression::new_long(self.at_micros),
        )];
        if let Some(bytes) = &self.fingerprint {
            let bytes = bytes.as_slice().try_into();
            let fingerprint = Fingerprint(bytes.map_err(|_| self.unreadable("fingerprint"))?);
            let value = RestrictedExpression::new_string(fingerprint.to_string());
            record.push((name.to_owned(), value));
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
