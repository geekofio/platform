//! What a kind lets an agent do, charter 2.11 and 3.2. The pinned policies know nothing of
//! kinds, so every decision the gateway makes about them is made here.

use geekofio_gateway::cedar_policy::{EntityUid, RestrictedExpression};
use geekofio_gateway::{Decision, DenyReason};
use geekofio_store::agents::Chain;
use geekofio_store::kinds::{self, Kind};
use geekofio_store::{StoreError, approval};
use sqlx::PgPool;

use crate::Call;
use crate::error::registry;
use crate::request::{Draft, Stage};

const APPROVED: &str = "kindApproved";

/// Refuses `action` unless the kind of every agent in `chain` has it.
pub(crate) fn permits(chain: &Chain, action: &str) -> Result<(), Box<DenyReason>> {
    kinds::allows(chain, action).map_err(not_permitted)
}

/// Whether `call` creates a subordinate, or funds one of the actor's own, whose kind has an
/// action that the actor's lacks. The actor is the last agent of `chain`, and `funded` is the
/// line of the agent to be funded.
pub(crate) fn wider(call: &Call, chain: &Chain, funded: Option<&Chain>) -> bool {
    let Some(parent) = chain.agents().last() else {
        return false;
    };
    let child = match call {
        Call::CreateSubordinate { kind, .. } => Some(kind),
        Call::FundSubordinate { .. } => funded.map(Chain::agents).and_then(|line| match line {
            [.., above, child] if above.uid == parent.uid => Some(&child.kind),
            _ => None,
        }),
        _ => None,
    };
    child.is_some_and(|child| !kinds::within(child, &parent.kind))
}

/// The subordinate's kind, `child`, refused if it has an action that the kind of `actor` lacks.
/// `actor` is the last agent of `chain`.
pub(crate) fn within_parent<'a>(
    child: Option<&'a Kind>,
    chain: &Chain,
    actor: &EntityUid,
    draft: &mut Draft,
) -> Result<&'a Kind, Box<DenyReason>> {
    let parent = chain.agents().last();
    let within = child
        .zip(parent)
        .filter(|(child, parent)| kinds::within(child, &parent.kind));
    let value = RestrictedExpression::new_bool(within.is_some());
    draft
        .record
        .push(("kindWithinParentKind".to_owned(), value));
    within.map_or_else(|| Err(not_permitted(actor)), |(child, _)| Ok(child))
}

/// Whether a subordinate of `kind` waits for a person. The record says whether the kind was
/// approved when the request at `stage` was asked: a claim reads that from the filed request, so
/// that it matches what was filed, though its own approval or another's has approved the kind
/// since. The filed word holds nothing open: [`stands`] is asked of a good claim.
pub(crate) async fn unapproved(
    pool: &PgPool,
    kind: &Kind,
    stage: Stage,
    draft: &mut Draft,
) -> Result<bool, Box<DenyReason>> {
    let filed = match stage {
        Stage::Call => None,
        Stage::Claim(request) => approval::filed_flag(pool, request, APPROVED)
            .await
            .map_err(registry)?,
    };
    let current = kinds::approved(pool, kind.name()).await.map_err(registry)?;
    let recorded = filed.unwrap_or(current);
    let value = RestrictedExpression::new_bool(recorded);
    draft.record.push((APPROVED.to_owned(), value));
    // A request that says the kind was approved is not taken at its word.
    Ok(!(recorded && current))
}

/// Refuses a claimed create whose kind has no approval that stands: its own request's
/// approval gave it one, unless it was filed saying the kind had one already.
pub(crate) async fn stands(
    pool: &PgPool,
    call: &Call,
    resource: &EntityUid,
) -> Result<(), Box<DenyReason>> {
    let Call::CreateSubordinate { kind, .. } = call else {
        return Ok(());
    };
    if kinds::approved(pool, kind.name()).await.map_err(registry)? {
        return Ok(());
    }
    Err(registry(StoreError::KindUnapproved(resource.to_string())))
}

/// A subordinate of a kind nobody has approved waits for a person, whatever the policies say.
pub(crate) fn held(decided: Decision, unapproved: bool) -> Decision {
    match decided {
        Decision::Allow if unapproved => Decision::NeedsApproval,
        decided => decided,
    }
}

fn not_permitted(agent: &EntityUid) -> Box<DenyReason> {
    Box::new(DenyReason::NotPermitted {
        principal: agent.clone(),
    })
}
