//! The audit log, charter 3.7.

use geekofio_audit::{Anchor, Head};
use geekofio_store::audit;
use sqlx::PgPool;

use crate::failure::Failure;
use crate::report::Report;
use crate::text::say;

/// Checks the whole log, and that it begins with `kept` if one is given.
pub(crate) async fn check(pool: &PgPool, kept: Option<Head>) -> Result<Head, Failure> {
    let anchor = match kept {
        Some(head) => Anchor::new(head).map_err(|error| Failure::Refused(error.to_string()))?,
        None => Anchor::never_anchored(),
    };
    Ok(audit::verify_from(pool, &anchor).await?)
}

pub(crate) async fn verify(
    pool: &PgPool,
    kept: Option<Head>,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    let head = check(pool, kept).await?;
    say!(out, "the log verifies: {} entries", head.count);
    if kept.is_some() {
        say!(out, "it still begins with the head given");
    } else {
        say!(
            out,
            "without a head kept from earlier, this cannot show that entries were cut off the end"
        );
    }
    say!(out, "keep this line somewhere else:");
    out.text.push_str(&head.to_line());
    Ok(())
}
