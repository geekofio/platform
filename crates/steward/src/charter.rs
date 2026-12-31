//! Which release of the charter is in force, as a person recorded it.

use std::path::Path;

use geekofio_gateway::PolicyFiles;
use geekofio_store::charter::{self, InForce};
use geekofio_store::text::hex;
use sqlx::PgPool;

use crate::checkout;
use crate::failure::{Failure, confirmed, failed_adopt};
use crate::report::Report;
use crate::text::{escape, say};

const WARNING: &str = "The record is kept for good. Nothing compares it with the policies the \
                       gateway loads yet, so recording it changes no permission today.";

fn release(out: &mut Report<'_>, commit: &[u8; 20], policies: &[u8; 32]) {
    say!(out, "  commit    {}", hex(commit));
    say!(out, "  policies  {}", hex(policies));
}

fn compared(out: &mut Report<'_>, policies: &[u8; 32]) {
    let carried = PolicyFiles::CARRIED.sha256();
    if *policies == carried {
        say!(out, "this build carries the same policies");
    } else {
        say!(out, "this build carries OTHER policies: {}", hex(&carried));
    }
}

pub(crate) async fn status(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    let InForce::Recorded {
        version,
        commit,
        policies,
    } = charter::in_force(pool).await?
    else {
        say!(out, "no charter version is recorded as in force");
        return Ok(());
    };
    let by = charter::recorded_by(pool).await?;
    say!(out, "charter in force: {version}");
    release(out, &commit, &policies);
    say!(out, "  recorded by {}", escape(&by));
    compared(out, &policies);
    Ok(())
}

pub(crate) async fn adopt(
    pool: &PgPool,
    version: &str,
    checkout: Option<&Path>,
    yes: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    let checkout = checkout.unwrap_or(Path::new(checkout::BUILT_WITH));
    let found = checkout::release(checkout, version)?;
    say!(out, "charter adopt: record {version} as in force");
    release(out, &found.commit, &found.policies);
    compared(out, &found.policies);
    say!(out, "{WARNING}");
    confirmed(yes)?;
    out.sending();
    charter::adopt(pool, &found).await.map_err(failed_adopt)?;
    out.written();
    say!(out, "done. {version} is in force.");
    Ok(())
}
