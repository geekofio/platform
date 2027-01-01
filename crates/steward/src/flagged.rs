//! Attempts at forbidden actions, charter 3.3. Agents choose the strings shown here.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use geekofio_audit::ReasonCode;
use geekofio_store::audit::{
    self, Attempt, Forbidden, More, Summary, forbidden_after, forbidden_by_agent, forbidden_since,
};
use geekofio_store::lease;
use sqlx::PgPool;

use crate::cap;
use crate::cli::Flagged;
use crate::failure::Failure;
use crate::report::Report;
use crate::text::{SHOWN, escape, rfc3339, say, utc};

/// Where the list of attempts starts, and why.
struct Window {
    since: SystemTime,
    why: &'static str,
}

/// From the last check-in, or from the first entry where there has been none.
async fn since_check_in(pool: &PgPool) -> Result<Window, Failure> {
    Ok(match lease::last_check_in(pool).await? {
        Some(since) => Window {
            since,
            why: "the last check-in",
        },
        None => Window {
            since: UNIX_EPOCH,
            why: "the start: there is no check-in",
        },
    })
}

fn asker(out: &mut Report<'_>, agent: Option<&str>) {
    match agent {
        Some(agent) => {
            out.field("agent", &escape(agent), Some(SHOWN));
        }
        // No bar, so that no agent's name reads as this.
        None => say!(out, "  agent     not recorded"),
    }
}

fn attempt(out: &mut Report<'_>, one: &Attempt) {
    let mark = match one.reason {
        ReasonCode::ForbiddenPermitted => "  !! POLICIES ALLOWED IT !!",
        _ => "",
    };
    say!(out, "attempt {}{mark}", one.sequence);
    say!(out, "  time      {}", utc(one.time));
    asker(out, one.agent.as_deref());
    out.field("action", &escape(&one.action), Some(SHOWN));
    if let Some(named) = &one.named_action {
        out.field("named", &escape(named), Some(SHOWN));
    }
    out.field("resource", &escape(&one.resource), Some(SHOWN));
    say!(out, "  reason    {}", one.reason.as_str());
}

/// What the policies would have allowed comes first, being the most serious.
fn summary(out: &mut Report<'_>, summary: &Summary) {
    match &summary.newest_permitted {
        Some(newest) => {
            say!(
                out,
                "!! THE POLICIES WOULD HAVE ALLOWED {}",
                summary.permitted
            );
            say!(out, "the newest of them:");
            attempt(out, newest);
        }
        None => say!(out, "the policies would have allowed: 0"),
    }
    let named = summary.agents.len() as u64;
    say!(
        out,
        "agents that asked: {}",
        named.saturating_add(summary.more_agents)
    );
    for one in &summary.agents {
        let allowed = match one.permitted {
            0 => String::new(),
            count => format!("  !! POLICIES ALLOWED {count} !!"),
        };
        say!(
            out,
            "  attempts: {}, newest: {}{allowed}",
            one.attempts,
            one.newest.sequence
        );
        asker(out, one.newest.agent.as_deref());
    }
    if summary.more_agents > 0 {
        say!(out, "agents not named here: {}", summary.more_agents);
    }
}

/// How many lie past the page, so that a floor never reads as a count.
fn not_shown(more: More) -> Option<String> {
    match more {
        More::Exactly(0) => None,
        More::Exactly(count) => Some(count.to_string()),
        More::AtLeast(floor) => Some(format!("more than {floor}, not counted further")),
    }
}

/// The command for the page before `sequence`, with its window where that can be written.
fn next_older(sequence: u64, since: SystemTime) -> String {
    let since = rfc3339(since).map_or_else(String::new, |since| format!(" --since {since}"));
    format!("flagged --before {sequence}{since}")
}

fn older(out: &mut Report<'_>, page: &Forbidden, window: &Window, before: Option<u64>) {
    if page.attempts.is_empty() {
        say!(out, "no attempts to list");
    }
    match (not_shown(page.more), page.attempts.last()) {
        (Some(count), Some(last)) => {
            say!(out, "older attempts not shown: {count}");
            say!(out, "next: {}", next_older(last.sequence, window.since));
        }
        _ => say!(out, "no older attempts in this window"),
    }
    if let (None, Some(newest)) = (before, page.attempts.first()) {
        say!(out, "what comes later: flagged --after {}", newest.sequence);
    }
}

fn newer(out: &mut Report<'_>, page: &Forbidden, after: u64) {
    let last = page.attempts.last().map_or(after, |last| last.sequence);
    match not_shown(page.more) {
        Some(count) => {
            say!(out, "newer attempts not shown: {count}");
            say!(out, "next: flagged --after {last}");
        }
        None => {
            say!(out, "no newer attempts");
            say!(out, "what comes later: flagged --after {last}");
        }
    }
}

async fn forward(pool: &PgPool, after: u64, out: &mut Report<'_>) -> Result<(), Failure> {
    let page = forbidden_after(pool, Some(after)).await?;
    say!(out, "attempts after {after}, oldest first");
    for one in &page.attempts {
        attempt(out, one);
    }
    newer(out, &page, after);
    Ok(())
}

/// `next`, after whatever had failed before it.
fn also(failed: Result<(), Failure>, next: Failure) -> Failure {
    match failed {
        Ok(()) => next,
        Err(first) => first.then(next),
    }
}

/// The summary, or why there is none, within `patience`.
async fn summarize(
    pool: &PgPool,
    since: SystemTime,
    patience: Duration,
) -> Result<Summary, Failure> {
    let summary = tokio::time::timeout(patience, forbidden_by_agent(pool, since)).await;
    let late = || Failure::Database("the summary did not arrive in time".to_owned());
    Ok(summary.map_err(|_| late())??)
}

pub(crate) async fn list(
    pool: &PgPool,
    asked: &Flagged,
    patience: Duration,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    out.can_show_a_request()?;
    if let Some(after) = asked.after {
        return forward(pool, after, out).await;
    }
    let mut failed = Ok(());
    let window = match asked.since {
        Some(since) => Window {
            since,
            why: "as --since asks",
        },
        None => since_check_in(pool).await.unwrap_or_else(|failure| {
            failed = Err(failure);
            Window {
                since: UNIX_EPOCH,
                why: "the start: the check-in cannot be read",
            }
        }),
    };
    say!(out, "since {}", utc(window.since));
    say!(out, "  that is, {}", window.why);
    if asked.before.is_none() {
        // It reads every attempt in the window, so it can time out where a page does not.
        match summarize(pool, window.since, patience).await {
            Ok(found) => summary(out, &found),
            Err(failure) => {
                say!(out, "summary unavailable, see the error");
                failed = Err(also(failed, failure));
            }
        }
    }
    let page = match forbidden_since(pool, window.since, asked.before).await {
        Ok(page) => page,
        Err(error) => return Err(also(failed, error.into())),
    };
    say!(out, "attempts, newest first");
    for one in &page.attempts {
        attempt(out, one);
    }
    older(out, &page, &window, asked.before);
    failed
}

/// How many attempts there are since the last check-in, without reading them all.
async fn count(pool: &PgPool) -> Result<String, Failure> {
    let window = since_check_in(pool).await?;
    let page = audit::forbidden_since(pool, window.since, None).await?;
    let shown = page.attempts.len() as u64;
    let (total, floor) = match page.more {
        More::Exactly(more) => (shown.saturating_add(more), ""),
        More::AtLeast(more) => (shown.saturating_add(more), "more than "),
    };
    let ever = if window.since == UNIX_EPOCH {
        " (no check-in yet)"
    } else {
        ""
    };
    let act = if total == 0 { "" } else { ", run `flagged`" };
    Ok(format!("{floor}{total}{ever}{act}"))
}

/// The two lines `status` shows of spending and forbidden attempts. Prints both, and fails
/// with the first that cannot be read.
pub(crate) async fn status(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    let mut failed = Ok(());
    let lines = [
        ("spending this month", cap::line(pool).await),
        ("forbidden since check-in", count(pool).await),
    ];
    for (name, value) in lines {
        match value {
            Ok(value) => say!(out, "{name}: {value}"),
            Err(failure) => {
                say!(out, "{name}: unavailable, see the error");
                failed = failed.and(Err(failure));
            }
        }
    }
    failed
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::cli::Cli;

    #[test]
    fn the_next_page_is_always_a_command_the_tool_takes() {
        let second = Duration::from_secs(1);
        for since in [UNIX_EPOCH - second, UNIX_EPOCH, UNIX_EPOCH + second] {
            let line = next_older(11, since);
            let args = std::iter::once("geekofio-steward").chain(line.split(' '));
            assert!(Cli::try_parse_from(args).is_ok(), "{line}");
        }
    }
}
