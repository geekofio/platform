//! The entries for the steward's stops, resumes, end of the pilot, adoptions of a charter
//! version and retirements of kinds. The steward cannot write the log, so they go in ahead of
//! the gateway's next entry.

use std::time::SystemTime;

use geekofio_audit::Entry;
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid, RestrictedExpression};
use geekofio_gateway::{ActionRequest, Decision};
use sqlx::PgConnection;

use crate::text::{Fingerprint, hex};
use crate::time::from_micros;
use crate::{StoreError, charter};

// Every act of the steward's the log has no entry for: the stops and resumes in the order they
// happened, then the end of the pilot, the adoptions in the order recorded and the retirements.
// The uids are the ones `entry` writes, and the indexes `audit_entry_one_per_steward_act`,
// `audit_entry_one_pilot_end`, `audit_entry_one_charter_adoption` and
// `audit_entry_one_kind_retirement` name the actions.
const UNLOGGED: &str = r#"
    select act.kind, act.stop_id, act.adoption_id,
           (pg_catalog.extract('epoch', act.at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8 as at_micros,
           act.fingerprint, act.charter_version, act.charter_commit, act.policies_sha256,
           act.sound, act.retired_kind
      from (
          select 'stop'::pg_catalog.text as kind, s.id as stop_id,
                 null::pg_catalog.int8 as adoption_id, s.stopped_at as at, s.fingerprint,
                 null::pg_catalog.text as charter_version,
                 null::pg_catalog.bytea as charter_commit,
                 null::pg_catalog.bytea as policies_sha256, true as sound,
                 null::pg_catalog.text as retired_kind
            from geekofio.steward_stop s
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"stopSystem"'
                        and e.resource operator(pg_catalog.=)
                            ('Geekofio::Stop::"' operator(pg_catalog.||)
                             s.id::pg_catalog.text operator(pg_catalog.||) '"'))
           union all
          select 'resume'::pg_catalog.text, r.stop_id, null, r.resumed_at, r.fingerprint,
                 null, null, null, true, null
            from geekofio.steward_resume r
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"resumeSystem"'
                        and e.resource operator(pg_catalog.=)
                            ('Geekofio::Stop::"' operator(pg_catalog.||)
                             r.stop_id::pg_catalog.text operator(pg_catalog.||) '"'))
           union all
          select 'pilotEnd'::pg_catalog.text, null::pg_catalog.int8, null, p.ended_at,
                 null::pg_catalog.bytea, null, null, null,
                 p.legal_entity_exists and p.insured and p.may_lawfully_employ
                     and p.results_published,
                 null
            from geekofio.pilot_end p
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"endPilot"'
                        and e.outcome operator(pg_catalog.=) 'allow'
                        and pg_catalog.cardinality(e.chain) operator(pg_catalog.=) 0)
           union all
          select 'adoption'::pg_catalog.text, null, c.id, c.recorded_at, null,
                 c.charter_version, c.charter_commit, c.policies_sha256, true, null
            from geekofio.charter_in_force c
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=)
                                'Geekofio::Action::"adoptCharterVersion"'
                        and e.resource operator(pg_catalog.=)
                            ('Geekofio::CharterAdoption::"' operator(pg_catalog.||)
                             c.id::pg_catalog.text operator(pg_catalog.||) '"')
                        and e.outcome operator(pg_catalog.=) 'allow'
                        and pg_catalog.cardinality(e.chain) operator(pg_catalog.=) 0)
           union all
          select 'retirement'::pg_catalog.text, null, null, t.retired_at, null,
                 null, null, null, true, k.name
            from geekofio.agent_kind_retirement t
            join geekofio.agent_kind k on k.id operator(pg_catalog.=) t.kind_id
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"retireKind"'
                        and e.resource operator(pg_catalog.=)
                            ('Geekofio::Kind::"' operator(pg_catalog.||)
                             k.name operator(pg_catalog.||) '"')
                        and e.outcome operator(pg_catalog.=) 'allow'
                        and pg_catalog.cardinality(e.chain) operator(pg_catalog.=) 0)
      ) act
     order by act.kind operator(pg_catalog.=) 'retirement',
              act.kind operator(pg_catalog.=) 'adoption', act.stop_id nulls last,
              act.adoption_id, act.kind operator(pg_catalog.=) 'resume', act.at
"#;

#[derive(sqlx::FromRow)]
pub(super) struct Act {
    kind: String,
    stop_id: Option<i64>,
    adoption_id: Option<i64>,
    at_micros: i64,
    fingerprint: Option<Vec<u8>>,
    charter_version: Option<String>,
    charter_commit: Option<Vec<u8>>,
    policies_sha256: Option<Vec<u8>>,
    sound: Option<bool>,
    retired_kind: Option<String>,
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
        mut self,
        previous: Option<&Entry>,
        now: SystemTime,
    ) -> Result<Entry, StoreError> {
        // Only the pilot's record comes marked unsound, and the log never takes one back.
        if self.sound != Some(true) {
            return Err(StoreError::PilotRecord);
        }
        let (action, resource, record) = match self.kind.as_str() {
            "stop" => (
                r#"Geekofio::Action::"stopSystem""#,
                self.stop()?,
                self.timed("noteFingerprint")?,
            ),
            "resume" => (
                r#"Geekofio::Action::"resumeSystem""#,
                self.stop()?,
                self.timed("reasonFingerprint")?,
            ),
            "pilotEnd" => {
                // The reader rejects a time it cannot hold.
                from_micros(self.at_micros).ok_or(StoreError::Time)?;
                (
                    r#"Geekofio::Action::"endPilot""#,
                    r#"Geekofio::Pilot::"pilot""#.to_owned(),
                    self.timed("")?,
                )
            }
            "adoption" => {
                let id = self.adoption_id;
                let id = id.ok_or_else(|| self.unreadable("resource"))?;
                let release = charter::read(
                    self.charter_version.take(),
                    self.charter_commit.take(),
                    self.policies_sha256.take(),
                )?;
                from_micros(self.at_micros).ok_or(StoreError::Time)?;
                let mut record = self.timed("")?;
                for (name, value) in [
                    ("version", release.version),
                    ("commit", hex(&release.commit)),
                    ("policiesSha256", hex(&release.policies)),
                ] {
                    let value = RestrictedExpression::new_string(value);
                    record.push((name.to_owned(), value));
                }
                (
                    r#"Geekofio::Action::"adoptCharterVersion""#,
                    format!(r#"Geekofio::CharterAdoption::"{id}""#),
                    record,
                )
            }
            "retirement" => {
                let name = self.retired_kind.take();
                let name = name.ok_or_else(|| self.unreadable("resource"))?;
                from_micros(self.at_micros).ok_or(StoreError::Time)?;
                (
                    r#"Geekofio::Action::"retireKind""#,
                    format!(r#"Geekofio::Kind::"{name}""#),
                    self.timed("")?,
                )
            }
            _ => return Err(self.unreadable("action")),
        };
        let action: EntityUid = action.parse().map_err(|_| self.unreadable("action"))?;
        let resource: EntityUid = resource.parse().map_err(|_| self.unreadable("resource"))?;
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

    fn stop(&self) -> Result<String, StoreError> {
        let id = self.stop_id.ok_or_else(|| self.unreadable("resource"))?;
        Ok(format!(r#"Geekofio::Stop::"{id}""#))
    }

    /// The time of the act, and the fingerprint under `name` where the act has one.
    fn timed(&self, name: &str) -> Result<Vec<(String, RestrictedExpression)>, StoreError> {
        let at = RestrictedExpression::new_long(self.at_micros);
        let mut record = vec![("atMicros".to_owned(), at)];
        if let Some(bytes) = &self.fingerprint {
            let bytes = bytes.as_slice().try_into();
            let fingerprint = Fingerprint(bytes.map_err(|_| self.unreadable("fingerprint"))?);
            let value = RestrictedExpression::new_string(fingerprint.to_string());
            record.push((name.to_owned(), value));
        }
        Ok(record)
    }

    fn unreadable(&self, column: &'static str) -> StoreError {
        StoreError::Row {
            sequence: None,
            column,
        }
    }
}
