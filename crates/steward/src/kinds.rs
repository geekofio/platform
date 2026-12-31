//! The kinds of agent a person has approved, which charter 2.11 makes a public list, and
//! their retirement.

use geekofio_store::kinds::{self, Kind};
use sqlx::PgPool;

use crate::failure::{Failure, confirmed, unsure};
use crate::report::Report;
use crate::text::{escape, say};

/// A kind's actions on one line.
pub(crate) fn actions(kind: &Kind) -> String {
    escape(&kind.actions().collect::<Vec<_>>().join(", "))
}

/// Each kind on the public list with its actions, and whether it is retired.
pub(crate) async fn list(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    let public = kinds::public(pool).await?;
    let retired = public.iter().filter(|listed| listed.retired).count();
    let approved = public.len() - retired;
    say!(out, "{approved} approved, {retired} retired");
    for listed in &public {
        say!(out);
        out.field("kind", &escape(listed.kind.name()), None);
        out.field("may", &actions(&listed.kind), None);
        if listed.retired {
            say!(out, "  RETIRED: nothing is created under it.");
        }
    }
    Ok(())
}

pub(crate) async fn retire(
    pool: &PgPool,
    name: &str,
    yes: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    let Some(kind) = kinds::find(pool, name).await? else {
        return Err(Failure::Refused(format!(
            "no kind is registered as {name}: nothing was written"
        )));
    };
    say!(out, "retire this kind:");
    out.field("kind", &escape(kind.name()), None);
    out.field("may", &actions(&kind), None);
    say!(
        out,
        "nothing is created under it again, and its name is never used again"
    );
    confirmed(yes)?;
    out.sending();
    kinds::retire(pool, name).await.map_err(unsure)?;
    out.written();
    say!(out, "retired {name}");
    Ok(())
}
