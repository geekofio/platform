//! The end of the pilot, charter 3.4.

use geekofio_store::pilot::{self, Confirmations, Ending, Pilot};
use sqlx::PgPool;

use crate::cli::Gates;
use crate::failure::{Failure, confirmed, failed_end};
use crate::report::Report;
use crate::text::{escape, say, utc};

/// The four gates in plain words, each the help of its flag.
pub(crate) const ENTITY: &str = "a legal entity exists";
pub(crate) const INSURED: &str = "it is insured";
pub(crate) const EMPLOY: &str =
    "it can lawfully employ where its workers are, directly or through an employer of record";
pub(crate) const MEASURES: &str = "the pilot's own pass measures in charter 5.7 are met";

const WARNING: &str = "This cannot be undone. After it, agents may be permitted real payments, \
                       contracts and outside messages once those actions exist.";

fn recorded(out: &mut Report<'_>, ending: &Ending) {
    say!(
        out,
        "the pilot ended: recorded {} by {}",
        utc(ending.at()),
        escape(ending.by())
    );
}

pub(crate) async fn status(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    match pilot::ended(pool).await? {
        Pilot::Running => say!(out, "the pilot has not ended"),
        Pilot::Ended(ending) => recorded(out, &ending),
    }
    Ok(())
}

pub(crate) async fn end(
    pool: &PgPool,
    gates: &Gates,
    yes: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    if let Pilot::Ended(ending) = pilot::ended(pool).await? {
        recorded(out, &ending);
        return Err(Failure::Refused(
            "nothing was written: the end of the pilot is already recorded".to_owned(),
        ));
    }
    say!(
        out,
        "pilot end: record that the pilot has ended, confirming"
    );
    let listed = [
        (gates.legal_entity_exists, "--legal-entity-exists", ENTITY),
        (gates.insured, "--insured", INSURED),
        (gates.can_lawfully_employ, "--can-lawfully-employ", EMPLOY),
        (gates.pass_measures_met, "--pass-measures-met", MEASURES),
    ];
    let mut missing = Vec::new();
    for (given, flag, words) in listed {
        say!(out, "  {flag}: {words}");
        if !given {
            missing.push(flag);
        }
    }
    say!(out, "{WARNING}");
    if !missing.is_empty() {
        return Err(Failure::Refused(format!(
            "nothing was written: confirm each gate with its own flag, still missing {}",
            missing.join(" ")
        )));
    }
    confirmed(yes)?;
    out.sending();
    let confirmations = Confirmations {
        legal_entity_exists: gates.legal_entity_exists,
        insured: gates.insured,
        may_lawfully_employ: gates.can_lawfully_employ,
        pass_measures_met: gates.pass_measures_met,
    };
    pilot::end(pool, confirmations).await.map_err(failed_end)?;
    out.written();
    say!(out, "done. the pilot has ended.");
    Ok(())
}
