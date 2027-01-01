//! The end of the pilot, charter 3.4.

use geekofio_store::pilot::{self, Confirmations, Ending, Pilot};
use sqlx::PgPool;

use crate::cli::Gates;
use crate::failure::{Failure, confirmed, failed_end, not_a_test_store};
use crate::report::Report;
use crate::text::{escape, say, utc};

/// The four gates in plain words, each the help of its flag.
pub(crate) const ENTITY: &str = "a legal entity exists";
pub(crate) const INSURED: &str = "it is insured";
pub(crate) const EMPLOY: &str =
    "it can lawfully employ where its workers are, directly or through an employer of record";
pub(crate) const RESULTS: &str =
    "the pilot's results against the measures in charter 5.7 are published, pass or fail";

const WARNING: &str = "This cannot be undone. Recording it changes no permission today, because \
                       nothing is gated on the record yet. A later version may permit agents real \
                       payments, contracts and outside messages once it is recorded.";

async fn recorded(pool: &PgPool, out: &mut Report<'_>, ending: &Ending) -> Result<(), Failure> {
    let by = pilot::recorded_by(pool).await?;
    say!(
        out,
        "the pilot ended: recorded {} by {}",
        utc(ending.at()),
        escape(&by)
    );
    Ok(())
}

pub(crate) async fn status(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    match pilot::ended(pool).await? {
        Pilot::Running => say!(out, "the pilot has not ended"),
        Pilot::Ended(ending) => recorded(pool, out, &ending).await?,
    }
    Ok(())
}

pub(crate) async fn end(
    pool: &PgPool,
    gates: &Gates,
    yes: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    not_a_test_store(pool).await?;
    if let Pilot::Ended(ending) = pilot::ended(pool).await? {
        recorded(pool, out, &ending).await?;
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
        (gates.results_published, "--results-published", RESULTS),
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
        results_published: gates.results_published,
    };
    pilot::end(pool, confirmations).await.map_err(failed_end)?;
    out.written();
    say!(out, "done. the pilot has ended.");
    Ok(())
}
