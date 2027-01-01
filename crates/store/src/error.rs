/// Why the store could not do what was asked.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the database refused or could not be reached: {0}")]
    Database(#[from] sqlx::Error),
    #[error("the migrations did not apply: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("the migration record cannot be trusted: {0}")]
    MigrationRecord(String),
    #[error("another session held the migration lock for too long")]
    MigrationBusy,
    #[error(
        "schema geekofio exists with no record of its migrations; an earlier build kept the \
         record in public._sqlx_migrations, so recreate the database"
    )]
    MigrationUnrecorded,
    #[error("no agent is registered as {0}")]
    AgentUnknown(String),
    #[error("an agent above {0} is missing")]
    AgentOrphan(String),
    #[error("the agent {0} is only proposed")]
    AgentProposed(String),
    #[error("the agent {0} is not a live proposal")]
    AgentNotProposed(String),
    #[error("the agent {0} is retired")]
    AgentRetired(String),
    #[error("the agent {0} has expired")]
    AgentExpired(String),
    #[error("the agent has more than seven agents above it")]
    AgentTooDeep,
    #[error("an agent is already registered as {0}")]
    AgentTaken(String),
    #[error("the parent {0} is not an active agent")]
    AgentParentInactive(String),
    #[error("the agent {0} would outlive its parent")]
    AgentOutlivesParent(String),
    #[error("there is already an orchestrator")]
    AgentSecondOrchestrator,
    #[error("another writer held the agent registry for too long")]
    AgentBusy,
    #[error("`{0}` does not name an agent")]
    AgentUid(String),
    #[error("a kind's name is 1 to 64 ASCII letters, digits, `.`, `_` or `-`")]
    KindName,
    #[error("a kind lists 1 to 64 actions, each of ASCII letters")]
    KindActions,
    #[error("{0} is not an action this build knows")]
    KindActionUnknown(String),
    #[error("the kind of {0} lists an action that its parent's does not")]
    KindWider(String),
    #[error("the kind {0} is registered with another list of actions")]
    KindDiffers(String),
    #[error("the kind of {0} cannot be read")]
    KindUnreadable(String),
    #[error("nobody has approved the kind of {0}")]
    KindUnapproved(String),
    #[error("the kind of {0} is retired")]
    KindRetired(String),
    #[error("the kind {0} is already retired")]
    KindAlreadyRetired(String),
    #[error("an active agent has the kind {0}")]
    KindInUse(String),
    #[error("no kind is registered as {0}")]
    KindUnknown(String),
    #[error("the steward has never checked in")]
    NoCheckIn,
    #[error("the system is stopped by the steward")]
    Stopped,
    #[error("a stop is being written")]
    StopInFlight,
    #[error(
        "max_prepared_transactions is above 0, where a stop's lock could outlive its session, so \
         no agent runs"
    )]
    PreparedTransactions,
    #[error("another writer held the lease for too long")]
    LeaseBusy,
    #[error("the period does not fit the database's clock")]
    Period,
    #[error("a stored time is outside the range this clock can hold")]
    Time,
    #[error("a request cannot wait longer than 30 days")]
    Wait,
    #[error("the context nests sets and records more than 32 deep")]
    Depth,
    #[error("the context is larger than the gateway takes")]
    Size,
    #[error("the gateway does not take this context: {0:?}")]
    Context(Box<geekofio_gateway::DenyReason>),
    #[error("the record of the pilot's end cannot be trusted")]
    PilotRecord,
    #[error("the record of the charter in force cannot be trusted")]
    CharterRecord,
    #[error("a stored request no longer matches its digest")]
    Altered,
    #[error("another writer held the audit log for too long")]
    Busy,
    #[error("another writer held the approval queue for too long")]
    ApprovalBusy,
    #[error("a stop came after the request was filed")]
    ApprovalEnded,
    #[error(transparent)]
    Audit(#[from] geekofio_audit::AuditError),
    #[error("the {column} of the stored entry {sequence:?} cannot be read back")]
    Row {
        sequence: Option<i64>,
        column: &'static str,
    },
    #[error("entry {sequence} does not fit the database's columns")]
    Unstorable { sequence: u64 },
    #[error("the database did not store entry {sequence} as it was written")]
    NotStored { sequence: u64 },
    #[error("a write in this transaction did not succeed, so none of it can be committed")]
    Spoiled,
}
