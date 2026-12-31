//! What the gateway carries out, inside the caller's transaction. Each writes the agent
//! registry before the ledger, the order [`Transaction`] gives.

use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_store::action::ActionId;
use geekofio_store::ledger::{self, LedgerError, Micros};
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

    pub(crate) async fn make(
        self,
        transaction: &mut Transaction,
        action: ActionId,
        parent: &EntityUid,
        child: &EntityUid,
    ) -> Result<(), EffectError> {
        let (parent, account) = (parent.to_string(), child.to_string());
        match self {
            Self::Create(budget) => {
                agents::activate_in(transaction, child).await?;
                let budget = Micros::new(budget)?;
                let memo = "budget of a new subordinate";
                ledger::delegate_in(transaction, &parent, &account, budget, memo, Some(action))
                    .await?;
            }
            Self::Fund(amount) => {
                let amount = Micros::new(amount)?;
                let memo = "funding of a subordinate";
                ledger::delegate_in(transaction, &parent, &account, amount, memo, Some(action))
                    .await?;
            }
            Self::Retire => {
                agents::retire_in(transaction, child).await?;
                let free = ledger::hold_return_in(transaction, &account).await?;
                // An account that overran holds nothing to give back.
                if free > 0 {
                    let free = Micros::new(free)?;
                    let memo = "returned at retirement";
                    ledger::give_back_in(transaction, &account, &parent, free, memo, Some(action))
                        .await?;
                }
            }
        }
        Ok(())
    }
}
