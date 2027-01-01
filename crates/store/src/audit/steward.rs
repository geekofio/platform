//! The entries for the stops, the steward's resumes, end of the pilot, adoptions of a charter
//! version, retirements of kinds and allowances of top-level agents, and for every retirement
//! of an agent, whoever made it.
//! The steward cannot write the log, so they go in ahead of the gateway's next entry.

use std::time::SystemTime;

use geekofio_audit::Entry;
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid, RestrictedExpression};
use geekofio_gateway::{ActionRequest, Decision};
use sqlx::PgConnection;

use crate::text::{Fingerprint, hex};
use crate::time::from_micros;
use crate::{StoreError, charter};

// Every act the log has no entry for: the stops and resumes in the order they happened, then the
// end of the pilot and the allowances by time, an allowance first on a tie, the adoptions in the
// order recorded, and the retirements of kinds and agents in the order made. The uids are the
// ones `entry` writes, and the indexes
// `audit_entry_one_per_steward_act`, `audit_entry_one_pilot_end`,
// `audit_entry_one_charter_adoption`, `audit_entry_one_kind_retirement`,
// `audit_entry_one_agent_retirement` and `audit_entry_one_allowance` name the actions.
const UNLOGGED: &str = r#"
    select act.kind, act.stop_id, act.adoption_id,
           (pg_catalog.extract('epoch', act.at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8 as at_micros,
           act.fingerprint, act.charter_version, act.charter_commit, act.policies_sha256,
           act.sound, act.retired_kind, act.retired_agent, act.retired_reason, act.by_role,
           act.stops_reviewed, act.allowance_id, act.monthly_micros
      from (
          select 'stop'::pg_catalog.text as kind, s.id as stop_id,
                 null::pg_catalog.int8 as adoption_id, s.stopped_at as at, s.fingerprint,
                 null::pg_catalog.text as charter_version,
                 null::pg_catalog.bytea as charter_commit,
                 null::pg_catalog.bytea as policies_sha256, true as sound,
                 null::pg_catalog.text as retired_kind,
                 null::pg_catalog.int8 as agent_id,
                 null::pg_catalog.text as retired_agent,
                 null::pg_catalog.text as retired_reason, s.by_role,
                 null::pg_catalog.int8 as stops_reviewed,
                 null::pg_catalog.int8 as allowance_id,
                 null::pg_catalog.int8 as monthly_micros
            from geekofio.steward_stop s
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"stopSystem"'
                        and e.resource operator(pg_catalog.=)
                            ('Geekofio::Stop::"' operator(pg_catalog.||)
                             s.id::pg_catalog.text operator(pg_catalog.||) '"'))
           union all
          select 'resume'::pg_catalog.text, r.stop_id, null, r.resumed_at, r.fingerprint,
                 null, null, null, true, null, null, null, null, null, r.stops_reviewed, null, null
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
                 null, null, null, null, null, null, null, null
            from geekofio.pilot_end p
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"endPilot"'
                        and e.outcome operator(pg_catalog.=) 'allow'
                        and pg_catalog.cardinality(e.chain) operator(pg_catalog.=) 0)
           union all
          select 'adoption'::pg_catalog.text, null, c.id, c.recorded_at, null,
                 c.charter_version, c.charter_commit, c.policies_sha256, true, null,
                 null, null, null, null, null, null, null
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
                 null, null, null, true, k.name, null, null, null, null, null, null, null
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
           union all
          -- A left join, so that a retirement whose agent cannot be read fails the append.
          select 'agentRetirement'::pg_catalog.text, null, null, t.retired_at, null,
                 null, null, null, true, null, t.agent_id, a.uid, t.reason, null, null, null, null
            from geekofio.agent_retirement t
            left join geekofio.agent a on a.id operator(pg_catalog.=) t.agent_id
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"retireAgent"'
                        and e.resource operator(pg_catalog.=) a.uid
                        and e.outcome operator(pg_catalog.=) 'allow'
                        and pg_catalog.cardinality(e.chain) operator(pg_catalog.=) 0)
           union all
          -- A top-level agent's allowance is the steward's act. A subordinate's is its
          -- parent's, logged with the call that made it. A left join, as below.
          select 'allowance'::pg_catalog.text, null, null, w.set_at, null,
                 null, null, null, true, null, null, g.uid, null, null, null, w.id,
                 w.monthly_micros
            from geekofio.agent_allowance_top() w
            left join geekofio.agent g on g.id operator(pg_catalog.=) w.agent_id
           where not exists (
                     select from geekofio.audit_entry e
                      where e.action operator(pg_catalog.=) 'Geekofio::Action::"setAllowance"'
                        and e.resource operator(pg_catalog.=)
                            ('Geekofio::Allowance::"' operator(pg_catalog.||)
                             w.id::pg_catalog.text operator(pg_catalog.||) '"')
                        and e.outcome operator(pg_catalog.=) 'allow'
                        and pg_catalog.cardinality(e.chain) operator(pg_catalog.=) 0)
      ) act
     order by act.kind operator(pg_catalog.=) any (array['retirement', 'agentRetirement']),
              act.kind operator(pg_catalog.=) 'adoption', act.stop_id nulls last,
              act.adoption_id, act.kind operator(pg_catalog.=) 'resume', act.at, act.agent_id,
              act.allowance_id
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
    retired_agent: Option<String>,
    retired_reason: Option<String>,
    by_role: Option<String>,
    stops_reviewed: Option<i64>,
    allowance_id: Option<i64>,
    monthly_micros: Option<i64>,
}

pub(super) async fn unlogged(transaction: &mut PgConnection) -> Result<Vec<Act>, StoreError> {
    Ok(sqlx::query_as(UNLOGGED)
        .fetch_all(&mut *transaction)
        .await?)
}

impl Act {
    /// The entry that records this act: no agent's chain, `allow`, and the fingerprint of any
    /// words written with it, never the words.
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
                self.stopped()?,
            ),
            "resume" => (
                r#"Geekofio::Action::"resumeSystem""#,
                self.stop()?,
                self.resumed()?,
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
            "agentRetirement" => {
                let agent = self.retired_agent.take();
                let agent = agent.ok_or_else(|| self.unreadable("resource"))?;
                // Another spelling would never match its entry, and would be entered again.
                let canonical = agent.parse::<EntityUid>().map(|uid| uid.to_string());
                if canonical.ok().as_ref() != Some(&agent) {
                    return Err(self.unreadable("resource"));
                }
                let reason = self.retired_reason.take();
                let reason = reason.ok_or_else(|| self.unreadable("context"))?;
                from_micros(self.at_micros).ok_or(StoreError::Time)?;
                let mut record = self.timed("")?;
                let reason = RestrictedExpression::new_string(reason);
                record.push(("reason".to_owned(), reason));
                (r#"Geekofio::Action::"retireAgent""#, agent, record)
            }
            "allowance" => {
                let id = self.allowance_id;
                let id = id.ok_or_else(|| self.unreadable("resource"))?;
                let agent = self.retired_agent.take();
                let agent = agent.ok_or_else(|| self.unreadable("context"))?;
                let monthly = self.monthly_micros;
                let monthly = monthly.ok_or_else(|| self.unreadable("context"))?;
                from_micros(self.at_micros).ok_or(StoreError::Time)?;
                let mut record = self.timed("")?;
                let agent = RestrictedExpression::new_string(agent);
                record.push(("agent".to_owned(), agent));
                let monthly = RestrictedExpression::new_long(monthly);
                record.push(("monthlyMicros".to_owned(), monthly));
                (
                    r#"Geekofio::Action::"setAllowance""#,
                    format!(r#"Geekofio::Allowance::"{id}""#),
                    record,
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

    /// A stop's record also says which role made it, where the stop says.
    fn stopped(&mut self) -> Result<Vec<(String, RestrictedExpression)>, StoreError> {
        let mut record = self.timed("noteFingerprint")?;
        if let Some(role) = self.by_role.take() {
            let role = RestrictedExpression::new_string(role);
            record.push(("byRole".to_owned(), role));
        }
        Ok(record)
    }

    /// A resume's record also says how many stops its review counted.
    fn resumed(&self) -> Result<Vec<(String, RestrictedExpression)>, StoreError> {
        let mut record = self.timed("reasonFingerprint")?;
        if let Some(reviewed) = self.stops_reviewed {
            let reviewed = RestrictedExpression::new_long(reviewed);
            record.push(("stopsReviewed".to_owned(), reviewed));
        }
        Ok(record)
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
