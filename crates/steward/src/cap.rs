//! The monthly spending cap.

use geekofio_store::ledger::{self, LedgerError, Micros, Spending};
use sqlx::PgPool;

use crate::failure::{Failure, confirmed, unsure};
use crate::report::Report;
use crate::text::{money, say, utc};

const REFUSED_ALL: &str = "so every cost is refused";

/// Why the spending could not be read. A read, so it says nothing of what was written.
fn unread(error: LedgerError) -> Failure {
    match error {
        LedgerError::Database(error) => error.into(),
        LedgerError::Busy => {
            Failure::Refused("the spending could not be read: the database is busy".to_owned())
        }
        error => Failure::Database(format!("the spending could not be read: {error}")),
    }
}

/// The cap and the month's spending, or none where no cap is set.
async fn read(pool: &PgPool) -> Result<Option<Spending>, Failure> {
    match ledger::spending(pool).await {
        Ok(spending) => Ok(Some(spending)),
        Err(LedgerError::NoCap) => Ok(None),
        Err(error) => Err(unread(error)),
    }
}

fn sum(micros: i64) -> String {
    format!("{} ({micros} millionths)", money(micros))
}

fn print(out: &mut Report<'_>, spending: Spending) {
    let Spending {
        cap_micros: cap,
        spent_micros: spent,
        month,
    } = spending;
    say!(out, "month from {}", utc(month));
    say!(out, "spending cap: {}", sum(cap));
    say!(out, "spent: {}", sum(spent));
    say!(out, "remaining: {}", sum(cap.saturating_sub(spent).max(0)));
    if spent > cap {
        say!(out, "over the cap by {}", sum(spent.saturating_sub(cap)));
    }
}

/// The month's spending against the cap, on one line.
pub(crate) async fn line(pool: &PgPool) -> Result<String, Failure> {
    Ok(match read(pool).await? {
        Some(spending) => format!(
            "{} of the {} cap",
            sum(spending.spent_micros),
            sum(spending.cap_micros)
        ),
        None => format!("no cap is set, {REFUSED_ALL}"),
    })
}

pub(crate) async fn show(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    match read(pool).await? {
        Some(spending) => print(out, spending),
        None => say!(out, "spending cap: none set, {REFUSED_ALL}"),
    }
    Ok(())
}

pub(crate) async fn set(
    pool: &PgPool,
    micros: i64,
    yes: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    let cap = Micros::new(micros)?;
    match read(pool).await? {
        Some(before) => {
            say!(out, "month from {}", utc(before.month));
            say!(out, "spent: {}", sum(before.spent_micros));
            say!(out, "old cap: {}", sum(before.cap_micros));
            say!(out, "new cap: {}", sum(micros));
            if micros < before.cap_micros {
                say!(
                    out,
                    "balances the allowances no longer fit under the cap are taken back at once"
                );
            }
            // A cost is at least a millionth, so a cap that is all spent stops them too.
            if micros <= before.spent_micros {
                say!(
                    out,
                    "THIS STOPS all further model and paid actions this month: the new cap is \
                     already spent."
                );
            }
        }
        None => {
            say!(out, "old cap: none set, {REFUSED_ALL}");
            say!(out, "new cap: {}", sum(micros));
        }
    }
    confirmed(yes)?;
    out.sending();
    ledger::set_cap(pool, cap).await.map_err(unsure)?;
    out.written();
    match read(pool).await {
        Ok(Some(after)) if after.cap_micros == micros => {
            say!(out, "done.");
            print(out, after);
        }
        other => {
            say!(out, "done.");
            let failure = other.map_or_else(
                |failure| failure,
                |after| {
                    let read = after.map_or_else(|| "none".to_owned(), |s| sum(s.cap_micros));
                    Failure::Database(format!("the cap in force now reads {read}"))
                },
            );
            out.unconfirmed(failure);
        }
    }
    Ok(())
}
