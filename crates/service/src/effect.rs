//! What the gateway carries out, inside the caller's transaction. Each writes the agent
//! registry before the ledger, the order [`Transaction`] gives.

use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_store::action::ActionId;
use geekofio_store::ledger::{self, LedgerError, Micros, Written};
use geekofio_store::{StoreError, Transaction, agents};

use crate::Call;
use crate::recheck::Subordinate;

/// Why an effect was not made. The transaction it was tried in is rolled back.
#[derive(Debug, thiserror::Error)]
pub enum EffectError {
    #[error(transparent)]
    Registry(#[from] StoreError),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
}

impl EffectError {
    /// Another writer was in the way, and the same effect may be tried again.
    pub(crate) fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Registry(StoreError::AgentBusy) | Self::Ledger(LedgerError::Busy)
        )
    }

    /// A rule of the registry or the ledger turned the effect down. Anything else says nothing
    /// about the action.
    pub(crate) fn is_final(&self) -> bool {
        matches!(
            self,
            Self::Registry(
                StoreError::AgentUnknown(_)
                    | StoreError::AgentNotProposed(_)
                    | StoreError::AgentRetired(_)
                    | StoreError::AgentExpired(_)
                    | StoreError::KindUnapproved(_)
                    | StoreError::KindRetired(_)
            ) | Self::Ledger(
                LedgerError::WouldOverdraw | LedgerError::Inactive | LedgerError::UnknownAccount
            )
        )
    }
}

/// A retirement moves money too, so a rule of the ledger can be what turns it down.
fn cascaded(error: StoreError) -> EffectError {
    match error {
        StoreError::Database(error) => EffectError::Ledger(error.into()),
        error => EffectError::Registry(error),
    }
}

/// The amounts are in millionths of a US dollar.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Effect {
    Create(i64),
    Fund(i64),
    Retire,
}

impl Effect {
    /// What carries `call` out, if the gateway can.
    pub(crate) fn of(call: &Call) -> Option<Self> {
        match call {
            Call::CreateSubordinate { budget_micros, .. } => Some(Self::Create(*budget_micros)),
            Call::FundSubordinate { amount_micros, .. } => Some(Self::Fund(*amount_micros)),
            Call::RetireSubordinate { .. } => Some(Self::Retire),
            _ => None,
        }
    }

    /// How `child` has to stand once the effect is made.
    pub(crate) fn leaves(self, child: &EntityUid) -> Subordinate<'_> {
        match self {
            Self::Create(_) | Self::Fund(_) => Subordinate::Active(child),
            Self::Retire => Subordinate::None,
        }
    }

    /// Returns the subordinate's monthly allowance after a budget was added to it.
    pub(crate) async fn make(
        self,
        transaction: &mut Transaction,
        action: ActionId,
        parent: &EntityUid,
        child: &EntityUid,
    ) -> Result<Option<i64>, EffectError> {
        let (parent, account) = (parent.to_string(), child.to_string());
        let (amount, memo) = match self {
            Self::Create(budget) => {
                agents::activate_in(transaction, child).await?;
                (budget, "budget of a new subordinate")
            }
            Self::Fund(amount) => (amount, "funding of a subordinate"),
            // The database retires all below and returns the money, under no action.
            Self::Retire => {
                agents::retire_in(transaction, child)
                    .await
                    .map_err(cascaded)?;
                return Ok(None);
            }
        };
        let amount = Micros::new(amount)?;
        let moved =
            ledger::delegate_in(transaction, &parent, &account, amount, memo, Some(action)).await?;
        // The allowance was written with the movement this action already made.
        if moved == Written::Before {
            return Ok(None);
        }
        let total = ledger::raise_allowance_in(transaction, &account, amount).await?;
        Ok(Some(total))
    }
}
