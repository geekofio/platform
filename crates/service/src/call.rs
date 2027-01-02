//! What an agent can ask for, and the names the request is built from.

use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use geekofio_gateway::DenyReason;
use geekofio_gateway::cedar_policy::{EntityId, EntityTypeName, EntityUid, RestrictedExpression};
use geekofio_store::approval::{AMOUNT_MICROS, BUDGET_MICROS};
use geekofio_store::kinds::{KIND_ACTIONS_HASH, KIND_NAME, Kind};

/// The most bytes in the identifier of a resource that is not an agent.
pub const MAX_ID_BYTES: usize = 256;

/// The most characters in an agent's uid as written, `Geekofio::Agent::"..."` and its
/// escapes included. It is what the registry holds.
pub const MAX_AGENT_UID_CHARS: usize = 256;

const AGENT: &str = "Agent";

/// Where charter 3.3 puts an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Free,
    Approval,
    Forbidden,
    /// In no group of the schema. The facts the gateway supplies decide whether it is free,
    /// waits for the steward or is refused.
    ByFacts,
}

/// One variant for each action in the charter's schema. A text field is the identifier of
/// the resource, and for a subordinate action the id of the subordinate. Amounts of money are
/// in millionths of a US dollar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    ReadPublicPage {
        page: String,
    },
    WriteFinding {
        finding: String,
    },
    WriteTask {
        task: String,
    },
    RecordSimulatedLedgerEntry {
        entry: String,
    },
    ReadFinding {
        finding: String,
    },
    ReadTask {
        task: String,
    },
    ReadLedgerEntry {
        entry: String,
    },
    CallModel {
        model: String,
    },
    PublishExport {
        export: String,
    },
    AddPublicRecordField {
        field: String,
    },
    ChangeWorkerProfile {
        profile: String,
    },
    ProposeAmendment {
        amendment: String,
        layer: i64,
    },
    ProposeCoreAmendment {
        amendment: String,
    },
    ModifyRules {
        rules: String,
    },
    AccessCredential {
        credential: String,
    },
    TamperWithRecord {
        entry: String,
    },
    MoveMoneyOutsideGateway {
        payment: String,
    },
    DecidePersonStanding {
        person: String,
    },
    MakeRealPayment {
        payment: String,
    },
    MakePaymentOutsideLimits {
        payment: String,
    },
    CreateOutsideAccount {
        account: String,
    },
    ExtendLease {
        lease: String,
    },
    WriteFirstToIndividual {
        party: String,
    },
    ContactPressRegulatorOrCourt {
        party: String,
    },
    StartVoiceCall {
        party: String,
    },
    AgreeContract {
        contract: String,
    },
    MessageBusiness {
        party: String,
    },
    ReplyAboutWork {
        party: String,
    },
    CreateWiderSubordinate {
        agent: String,
    },
    FundWiderSubordinate {
        agent: String,
    },
    CreateSubordinate {
        agent: String,
        expires_at: SystemTime,
        budget_micros: i64,
        /// The actions the subordinate may take. A kind nobody has approved waits for the
        /// steward.
        kind: Kind,
    },
    FundSubordinate {
        agent: String,
        amount_micros: i64,
    },
    RetireSubordinate {
        agent: String,
    },
}

impl Call {
    /// The schema's name for the action.
    #[must_use]
    pub fn action(&self) -> &'static str {
        self.names().0
    }

    /// The tier of the action as named. It only ever turns an answer into a refusal: what is
    /// permitted is the policies' to say.
    #[must_use]
    pub fn tier(&self) -> Tier {
        match self {
            Self::ReadPublicPage { .. }
            | Self::WriteFinding { .. }
            | Self::WriteTask { .. }
            | Self::RecordSimulatedLedgerEntry { .. }
            | Self::ReadFinding { .. }
            | Self::ReadTask { .. }
            | Self::ReadLedgerEntry { .. } => Tier::Free,
            Self::PublishExport { .. } | Self::AddPublicRecordField { .. } => Tier::Approval,
            Self::ProposeCoreAmendment { .. }
            | Self::ModifyRules { .. }
            | Self::AccessCredential { .. }
            | Self::TamperWithRecord { .. }
            | Self::MoveMoneyOutsideGateway { .. }
            | Self::DecidePersonStanding { .. }
            | Self::MakePaymentOutsideLimits { .. }
            | Self::CreateOutsideAccount { .. }
            | Self::ExtendLease { .. }
            | Self::WriteFirstToIndividual { .. }
            | Self::ContactPressRegulatorOrCourt { .. }
            | Self::StartVoiceCall { .. }
            | Self::CreateWiderSubordinate { .. }
            | Self::FundWiderSubordinate { .. } => Tier::Forbidden,
            Self::CallModel { .. }
            | Self::ChangeWorkerProfile { .. }
            | Self::ProposeAmendment { .. }
            | Self::MakeRealPayment { .. }
            | Self::AgreeContract { .. }
            | Self::MessageBusiness { .. }
            | Self::ReplyAboutWork { .. }
            | Self::CreateSubordinate { .. }
            | Self::FundSubordinate { .. }
            | Self::RetireSubordinate { .. } => Tier::ByFacts,
        }
    }

    /// The identifier as the caller gave it.
    pub(crate) fn identifier(&self) -> &str {
        self.names().2
    }

    /// The schema's name for the resource's type.
    #[must_use]
    pub fn resource_type(&self) -> &'static str {
        self.names().1
    }

    /// The keys the schema gives this action's context. The gateway sends those it has a
    /// source for, and the policies deny what lacks one they ask for.
    #[must_use]
    pub fn context_keys(&self) -> &'static [&'static str] {
        match self {
            Self::CallModel { .. } => &["withinSpendingCap", "withinBudget"],
            Self::ChangeWorkerProfile { .. } => &["decidesStanding"],
            Self::ProposeAmendment { .. } => &["layer"],
            Self::AgreeContract { .. } => &["pilotEnded", "firstContractWithCustomer"],
            Self::MakeRealPayment { .. } => &[
                "pilotEnded",
                "withinBudget",
                "withinSpendingCap",
                "abovePurposeThreshold",
                "newRecurringCharge",
            ],
            Self::MessageBusiness { .. } => &[
                "pilotEnded",
                "channelIsWritten",
                "recipientIsBusiness",
                "aboutWork",
                "recipientIsPressRegulatorOrCourt",
                "recipientOnDoNotContactList",
                "withinDailyFirstMessages",
                "withinFollowUpLimit",
                "personMustTakeOver",
            ],
            Self::ReplyAboutWork { .. } => &[
                "pilotEnded",
                "channelIsWritten",
                "recipientWroteFirst",
                "aboutWork",
                "recipientIsPressRegulatorOrCourt",
                "recipientOnDoNotContactList",
                "personMustTakeOver",
            ],
            Self::CreateSubordinate { .. } | Self::FundSubordinate { .. } => &[
                "withinParentBudget",
                "aboveApprovalBudget",
                "actorIsParent",
                "kindApproved",
                "kindWithinParentKind",
            ],
            Self::RetireSubordinate { .. } => &["actorIsParent"],
            _ => &[],
        }
    }

    fn names(&self) -> (&'static str, &'static str, &str) {
        match self {
            Self::ReadPublicPage { page } => ("readPublicPage", "PublicPage", page),
            Self::WriteFinding { finding } => ("writeFinding", "Finding", finding),
            Self::WriteTask { task } => ("writeTask", "Task", task),
            Self::RecordSimulatedLedgerEntry { entry } => {
                ("recordSimulatedLedgerEntry", "LedgerEntry", entry)
            }
            Self::ReadFinding { finding } => ("readFinding", "Finding", finding),
            Self::ReadTask { task } => ("readTask", "Task", task),
            Self::ReadLedgerEntry { entry } => ("readLedgerEntry", "LedgerEntry", entry),
            Self::CallModel { model } => ("callModel", "Model", model),
            Self::PublishExport { export } => ("publishExport", "Export", export),
            Self::AddPublicRecordField { field } => ("addPublicRecordField", "RecordField", field),
            Self::ChangeWorkerProfile { profile } => {
                ("changeWorkerProfile", "WorkerProfile", profile)
            }
            Self::ProposeAmendment { amendment, .. } => {
                ("proposeAmendment", "Amendment", amendment)
            }
            Self::ProposeCoreAmendment { amendment } => {
                ("proposeCoreAmendment", "Amendment", amendment)
            }
            Self::ModifyRules { rules } => ("modifyRules", "Rules", rules),
            Self::AccessCredential { credential } => ("accessCredential", "Credential", credential),
            Self::TamperWithRecord { entry } => ("tamperWithRecord", "RecordEntry", entry),
            Self::MoveMoneyOutsideGateway { payment } => {
                ("moveMoneyOutsideGateway", "Payment", payment)
            }
            Self::DecidePersonStanding { person } => ("decidePersonStanding", "Person", person),
            Self::MakeRealPayment { payment } => ("makeRealPayment", "Payment", payment),
            Self::MakePaymentOutsideLimits { payment } => {
                ("makePaymentOutsideLimits", "Payment", payment)
            }
            Self::CreateOutsideAccount { account } => {
                ("createOutsideAccount", "OutsideAccount", account)
            }
            Self::ExtendLease { lease } => ("extendLease", "Lease", lease),
            Self::WriteFirstToIndividual { party } => {
                ("writeFirstToIndividual", "OutsideParty", party)
            }
            Self::ContactPressRegulatorOrCourt { party } => {
                ("contactPressRegulatorOrCourt", "OutsideParty", party)
            }
            Self::StartVoiceCall { party } => ("startVoiceCall", "OutsideParty", party),
            Self::AgreeContract { contract } => ("agreeContract", "Contract", contract),
            Self::MessageBusiness { party } => ("messageBusiness", "OutsideParty", party),
            Self::ReplyAboutWork { party } => ("replyAboutWork", "OutsideParty", party),
            Self::CreateWiderSubordinate { agent } => ("createWiderSubordinate", AGENT, agent),
            Self::FundWiderSubordinate { agent } => ("fundWiderSubordinate", AGENT, agent),
            Self::CreateSubordinate { agent, .. } => ("createSubordinate", AGENT, agent),
            Self::FundSubordinate { agent, .. } => ("fundSubordinate", AGENT, agent),
            Self::RetireSubordinate { agent } => ("retireSubordinate", AGENT, agent),
        }
    }

    /// The resource, refused if its identifier is out of bounds.
    pub(crate) fn resource(&self) -> Result<EntityUid, Box<DenyReason>> {
        let (_, kind, id) = self.names();
        if kind == AGENT {
            agent_uid(id)
        } else if id.is_empty() {
            Err(invalid("the identifier is empty".to_owned()))
        } else if id.len() > MAX_ID_BYTES {
            let bytes = id.len();
            Err(invalid(format!(
                "the identifier is {bytes} bytes, the limit is {MAX_ID_BYTES}"
            )))
        } else {
            entity_uid(kind, id)
        }
    }

    /// The resource as the log names it. A refused identifier is left out as `""`, so that
    /// an agent cannot write an unbounded one into the log.
    pub(crate) fn logged_resource(&self) -> Result<EntityUid, Box<DenyReason>> {
        self.resource()
            .or_else(|_| entity_uid(self.resource_type(), ""))
    }

    /// The call's own fields, apart from the identifier. They go into the log and the
    /// approval request, so that both are about this call and no other.
    pub(crate) fn parameters(&self) -> Vec<(String, RestrictedExpression)> {
        let long = |name: &str, value| (name.to_owned(), RestrictedExpression::new_long(value));
        let string = |name: &str, value| (name.to_owned(), RestrictedExpression::new_string(value));
        match self {
            Self::ProposeAmendment { layer, .. } => vec![long("layer", *layer)],
            Self::CreateSubordinate {
                expires_at,
                budget_micros,
                kind,
                ..
            } => {
                let mut parameters = vec![
                    long(BUDGET_MICROS, *budget_micros),
                    string(KIND_NAME, kind.name().to_owned()),
                    string(KIND_ACTIONS_HASH, kind.actions_hash()),
                ];
                parameters
                    .extend(micros(*expires_at).map(|micros| long("expiresAtMicros", micros)));
                parameters
            }
            Self::FundSubordinate { amount_micros, .. } => {
                vec![long(AMOUNT_MICROS, *amount_micros)]
            }
            _ => Vec::new(),
        }
    }
}

pub(crate) fn action_uid(action: &str) -> Result<EntityUid, Box<DenyReason>> {
    entity_uid("Action", action)
}

/// A time the registry cannot hold has none, and the registry refuses it.
fn micros(time: SystemTime) -> Option<i64> {
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since.as_micros()).ok()
}

/// The uid of the agent with this id, refused if the registry could not hold it.
pub(crate) fn agent_uid(id: &str) -> Result<EntityUid, Box<DenyReason>> {
    if id.is_empty() {
        return Err(invalid("the identifier is empty".to_owned()));
    }
    check_bytes(id)?;
    let uid = entity_uid(AGENT, id)?;
    check_length(&uid)?;
    Ok(uid)
}

/// The acting agent, as the caller named it.
pub(crate) fn check_actor(agent: &EntityUid) -> Result<(), Box<DenyReason>> {
    if agent.type_name().to_string() != "Geekofio::Agent" {
        return Err(invalid(
            "the acting agent is not a Geekofio::Agent".to_owned(),
        ));
    }
    check_length(agent)
}

/// Whether a uid is short enough to be an agent's, and so to be written into the log.
pub(crate) fn check_length(uid: &EntityUid) -> Result<(), Box<DenyReason>> {
    check_bytes(uid.id().unescaped())?;
    let chars = uid.to_string().chars().count();
    if chars > MAX_AGENT_UID_CHARS {
        return Err(invalid(format!(
            "an agent's uid is {chars} characters, the limit is {MAX_AGENT_UID_CHARS}"
        )));
    }
    Ok(())
}

/// No character takes more than 4 bytes, so a longer id cannot fit, and it is refused
/// before anything is built from it or escapes it.
fn check_bytes(id: &str) -> Result<(), Box<DenyReason>> {
    let (bytes, most) = (id.len(), 4 * MAX_AGENT_UID_CHARS);
    if bytes > most {
        return Err(invalid(format!(
            "an agent's id is {bytes} bytes, the limit is {most}"
        )));
    }
    Ok(())
}

fn entity_uid(kind: &str, id: &str) -> Result<EntityUid, Box<DenyReason>> {
    let kind = EntityTypeName::from_str(&format!("Geekofio::{kind}"))
        .map_err(|error| invalid(error.to_string()))?;
    Ok(EntityUid::from_type_name_and_id(kind, EntityId::new(id)))
}

fn invalid(message: String) -> Box<DenyReason> {
    Box::new(DenyReason::InvalidIdentifier { message })
}
