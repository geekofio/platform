//! One screen.

use geekofio_store::approval::{self, Pending};
use geekofio_store::{gate, lease, stop};
use sqlx::PgPool;

use crate::failure::Failure;
use crate::report::Report;
use crate::text::say;
use crate::{agents, flagged, log, reservations};

/// Prints every part it can, and fails with the first that it cannot.
pub(crate) async fn show(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    let mut failed = Ok(());
    let lease = crate::lease::describe(&lease::read(pool).await).map(|(line, _)| line);
    part(out, &mut failed, "lease", lease);
    match gate::sessions(pool).await {
        Ok(sessions) => crate::stop::held(out, &sessions),
        Err(error) => part(out, &mut failed, "stop lock", Err(error.into())),
    }
    match stop::latest(pool).await {
        Ok(Some(latest)) => {
            failed = failed.and(crate::stop::describe(pool, out, &latest).await);
        }
        Ok(None) => {}
        Err(error) => part(out, &mut failed, "last stop", Err(error.into())),
    }
    let waiting = approval::pending(pool).await.map_err(Failure::from);
    let waiting = waiting.map(|entries| {
        let damaged = entries
            .iter()
            .filter(|entry| !matches!(entry, Pending::Intact(_)))
            .count();
        match damaged {
            0 => entries.len().to_string(),
            _ => format!(
                "{}, of which {damaged} ALTERED or UNREADABLE",
                entries.len()
            ),
        }
    });
    part(out, &mut failed, "requests waiting", waiting);
    let log = log::check(pool, None)
        .await
        .map(|head| format!("{} entries, verifies", head.count));
    part(out, &mut failed, "audit log", log);
    failed = failed.and(flagged::status(pool, out).await);
    let open = reservations::line(pool).await;
    part(out, &mut failed, "open reservations", open);
    say!(out, "root agents");
    if let Err(failure) = agents::roots(pool, out).await {
        say!(out, "  CANNOT BE READ");
        failed = failed.and(Err(failure));
    }
    failed
}

fn part(
    out: &mut Report<'_>,
    failed: &mut Result<(), Failure>,
    name: &str,
    value: Result<String, Failure>,
) {
    match value {
        Ok(value) => say!(out, "{name}: {value}"),
        Err(failure) => {
            say!(out, "{name}: CANNOT BE TRUSTED, see the error");
            if failed.is_ok() {
                *failed = Err(failure);
            }
        }
    }
}
