//! The kinds of agent a person has approved, which charter 2.11 makes a public list.

use geekofio_store::kinds::{self, Kind};
use sqlx::PgPool;

use crate::failure::Failure;
use crate::report::Report;
use crate::text::{escape, say};

/// A kind's actions on one line.
pub(crate) fn actions(kind: &Kind) -> String {
    escape(&kind.actions().collect::<Vec<_>>().join(", "))
}

/// Each approved kind's name and actions, and nothing else.
pub(crate) async fn list(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    let approved = kinds::public(pool).await?;
    say!(out, "{} approved", approved.len());
    for kind in &approved {
        say!(out);
        out.field("kind", &escape(kind.name()), None);
        out.field("may", &actions(kind), None);
    }
    Ok(())
}
