use geekofio_audit::{Anchor, Head};
use geekofio_store::audit;
use sqlx::PgPool;

use crate::{AnchorError, AnchorStore};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The log has never been anchored, and the store must be empty. Nothing vouches for
    /// the history that is there, so an operator chooses this by hand, once. It is never
    /// the answer to heads that have gone missing.
    FirstRun,
    /// The store must hold the heads of earlier runs.
    Ordinary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Anchored(Head),
    /// The log has not grown since this head, the newest one stored.
    Unchanged(Head),
    /// There is nothing to anchor.
    EmptyLog,
}

/// Checks the log against every stored head and, if it still begins with each of them,
/// stores its current head. On an error nothing is stored.
pub async fn anchor_once<S: AnchorStore>(
    pool: &PgPool,
    store: &S,
    mode: Mode,
) -> Result<Outcome, AnchorError> {
    // Held until this returns, so no other run adds a head this one has not checked.
    let lock = store.lock().await?;
    let heads = store.list(&lock).await?;
    let anchors = match (heads.is_empty(), mode) {
        (true, Mode::FirstRun) => vec![Anchor::never_anchored()],
        (true, Mode::Ordinary) => return Err(AnchorError::NoAnchors),
        (false, Mode::FirstRun) => return Err(AnchorError::AlreadyAnchored),
        (false, Mode::Ordinary) => heads
            .iter()
            .map(|head| Anchor::new(*head))
            .collect::<Result<_, _>>()?,
    };
    // Only the head of what was just verified is stored, never one read afterwards.
    let head = audit::verify_from_all(pool, &anchors).await?;
    if head.count == 0 {
        return Ok(Outcome::EmptyLog);
    }
    // Added even if it is listed: the run that wrote it may have died before it was durable.
    store.add(&lock, &head).await?;
    Ok(if heads.last() == Some(&head) {
        Outcome::Unchanged(head)
    } else {
        Outcome::Anchored(head)
    })
}
