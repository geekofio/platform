#![allow(dead_code)]

pub mod act;
#[path = "../../../store/tests/common/any.rs"]
pub mod any;
#[path = "../../../gateway/tests/common/charter.rs"]
pub mod charter;
pub mod held;
pub mod kinds;
pub mod recorded;

use std::cell::{Cell, RefCell};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use any::agents;
use geekofio_audit::{Anchor, Head};
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_gateway::{DenyReason, PolicyFiles};
use geekofio_service::{ApprovalRefusal, Call, Config, Gateway, Outcome, Permit, Refusal};
use geekofio_store::approval::{self, Filed, Pending, RequestId};
use geekofio_store::ledger::{self, Account, Micros};
use geekofio_store::{audit, lease};
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};

pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);
pub const THRESHOLD: i64 = 500;
/// What each agent holds once the budgets are delegated.
pub const BOSS_HOLDS: i64 = 6_000;
pub const LEAD_HOLDS: i64 = 3_000;
pub const WORKER_HOLDS: i64 = 1_000;

/// The orchestrator, its subordinate and the subordinate of that one.
pub const THREE: [&str; 3] = ["boss", "lead", "worker"];

pub fn uid(name: &str) -> EntityUid {
    format!("Geekofio::Agent::{name:?}").parse().unwrap()
}

/// The uid as the log holds it.
pub fn text(name: &str) -> String {
    uid(name).to_string()
}

/// A time within every registered agent's, the same at each call, as a call that is claimed
/// has to be.
pub fn soon() -> SystemTime {
    static SOON: OnceLock<SystemTime> = OnceLock::new();
    *SOON.get_or_init(|| SystemTime::now() + DAY / 2)
}

#[derive(Debug, sqlx::FromRow)]
pub struct Row {
    pub sequence: i64,
    pub chain: Vec<String>,
    pub action: String,
    pub resource: String,
    pub context: String,
    pub outcome: String,
    pub reason: Option<String>,
    pub detail: Option<Vec<u8>>,
    pub hash: Vec<u8>,
}

impl Row {
    pub fn detail(&self) -> String {
        String::from_utf8(self.detail.clone().unwrap_or_default()).unwrap()
    }
}

// The entries no call asks for, which the gateway writes ahead of its next one: the adoption
// and the retirements of agents.
const UNASKED: &str =
    r#"('Geekofio::Action::"adoptCharterVersion"', 'Geekofio::Action::"retireAgent"')"#;

pub struct World {
    pub owner: PgPool,
    pub books: PgPool,
    pub steward: PgPool,
    pub gateway: Gateway,
    /// Calls and claims that came to an outcome.
    decided: Cell<i64>,
    heads: RefCell<Vec<Head>>,
}

pub async fn session(pool: &PgPool, role: &'static str, connections: u32) -> PgPool {
    PgPoolOptions::new()
        .max_connections(connections)
        .after_connect(move |connection, _| {
            Box::pin(async move {
                sqlx::raw_sql(role).execute(connection).await?;
                Ok(())
            })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap()
}

pub fn config() -> Config {
    Config {
        approval_threshold_micros: THRESHOLD,
        approval_wait: DAY,
        key_connections: 8,
    }
}

/// Over the carried files. It permits only while they are the ones recorded.
pub fn gateway_over(pool: PgPool) -> Gateway {
    Gateway::new(PolicyFiles::CARRIED, pool, config()).unwrap()
}

impl World {
    /// `boss` over `lead` over `worker`, `peer` under `boss`, each with an account, the money
    /// delegated down, and a current lease.
    pub async fn new(pool: PgPool) -> Self {
        let world = Self::unleased(pool).await;
        lease::check_in(&world.steward, DAY).await.unwrap();
        world
    }

    pub async fn unleased(pool: PgPool) -> Self {
        let world = Self::unrecorded(pool).await;
        world.record(PolicyFiles::CARRIED).await;
        world
    }

    /// With no charter recorded as in force, and no lease.
    pub async fn unrecorded(pool: PgPool) -> Self {
        geekofio_store::migrate(&pool).await.unwrap();
        let books = session(&pool, "set role geekofio_gateway", 2).await;
        let steward = session(&pool, "set role geekofio_steward", 1).await;
        let gateway = gateway_over(books.clone());
        let world = Self {
            owner: pool,
            books,
            steward,
            gateway,
            decided: Cell::new(0),
            heads: RefCell::new(Vec::new()),
        };
        agents::create_root(&world.steward, &uid("boss"), true, SystemTime::now() + DAY)
            .await
            .unwrap();
        for (agent, parent) in [("lead", "boss"), ("worker", "lead"), ("peer", "boss")] {
            world.join(parent, agent).await;
        }
        let micros = |amount| Micros::new(amount).unwrap();
        ledger::fund(&world.owner, &text("boss"), micros(10_000), "month", None)
            .await
            .unwrap();
        for (parent, child, amount) in [
            ("boss", "lead", LEAD_HOLDS + WORKER_HOLDS),
            ("lead", "worker", WORKER_HOLDS),
        ] {
            ledger::delegate(
                &world.books,
                &text(parent),
                &text(child),
                micros(amount),
                "budget",
                None,
            )
            .await
            .unwrap();
        }
        world
    }

    /// How many entries the calls have put in the log.
    pub async fn entries(&self) -> i64 {
        self.count(&format!(
            "geekofio.audit_entry where action not in {UNASKED}"
        ))
        .await
    }

    pub async fn join(&self, parent: &str, agent: &str) {
        agents::propose_subordinate(&self.books, &uid(parent), &uid(agent), soon())
            .await
            .unwrap();
        agents::activate(&self.books, &uid(agent)).await.unwrap();
    }

    pub async fn holds(&self, agent: &str) -> i64 {
        ledger::balance(&self.books, Account::Agent(&text(agent)))
            .await
            .unwrap()
    }

    pub async fn sql(&self, sql: impl Into<String>) {
        sqlx::raw_sql(AssertSqlSafe(sql.into()))
            .execute(&self.owner)
            .await
            .unwrap();
    }

    pub async fn count(&self, from: &str) -> i64 {
        sqlx::query_scalar(AssertSqlSafe(format!("select count(*) from {from}")))
            .fetch_one(&self.owner)
            .await
            .unwrap()
    }

    pub async fn log(&self) -> Vec<Row> {
        sqlx::query_as(AssertSqlSafe(format!(
            "select sequence, chain, action, resource, context::text, outcome, reason, detail,
                    hash
               from geekofio.audit_entry where action not in {UNASKED} order by sequence"
        )))
        .fetch_all(&self.owner)
        .await
        .unwrap()
    }

    pub async fn last(&self) -> Row {
        self.log().await.pop().expect("an entry")
    }

    /// Another session that holds the table until it commits.
    pub async fn hold_table(&self, table: &str, mode: &str) -> Transaction<'static, Postgres> {
        self.hold(format!("lock table geekofio.{table} in {mode} mode"))
            .await
    }

    /// Another session that holds the lock every append to the log takes.
    pub async fn hold_log(&self) -> Transaction<'static, Postgres> {
        self.hold("select pg_advisory_xact_lock(7450479463790048372)".to_owned())
            .await
    }

    pub async fn hold(&self, sql: String) -> Transaction<'static, Postgres> {
        let mut held = self.owner.begin().await.unwrap();
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(&mut *held)
            .await
            .unwrap();
        held
    }

    /// Returns once `sessions` wait for a lock in a statement that names `what`.
    pub async fn until_waiting(&self, sessions: i64, what: &str) {
        let waiting = format!(
            "pg_stat_activity where datname = current_database()
               and wait_event_type = 'Lock' and query like '%{what}%'"
        );
        for _ in 0..1000 {
            if self.count(&waiting).await == sessions {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{sessions} sessions did not wait in {what}");
    }

    /// The log grew by exactly `entries`.
    pub async fn tally(&self, entries: i64) {
        self.decided.set(self.decided.get() + entries);
        assert_eq!(self.entries().await, self.decided.get());
        if self.decided.get() % 3 != 0 {
            let head = audit::head(&self.books).await.unwrap();
            self.heads.borrow_mut().push(head);
        }
    }

    pub async fn call(&self, agent: &str, call: Call) -> Outcome {
        self.call_as(&uid(agent), call).await
    }

    pub async fn call_as(&self, agent: &EntityUid, call: Call) -> Outcome {
        let outcome = self.gateway.call(agent, call).await.unwrap();
        self.tally(1).await;
        outcome
    }

    pub async fn claim(&self, agent: &str, call: Call, id: RequestId) -> Outcome {
        let outcome = self.gateway.claim(&uid(agent), call, id).await.unwrap();
        // A claim that gets as far as the queue logs what came of it.
        let queued = !matches!(outcome, Outcome::Refused(Refusal::Denied(_)));
        self.tally(if queued { 2 } else { 1 }).await;
        outcome
    }

    pub async fn pending(&self) -> Vec<Filed> {
        approval::pending(&self.steward)
            .await
            .unwrap()
            .into_iter()
            .map(|pending| match pending {
                Pending::Intact(filed) => filed,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    pub async fn answer(&self, id: RequestId, approved: bool) {
        let filed = self.pending().await;
        let digest = filed.iter().find(|filed| filed.id == id).unwrap().digest;
        approval::decide(&self.steward, id, approved, &digest)
            .await
            .unwrap();
    }

    /// Moves a request's life into the past, which only the tables' owner can do.
    pub async fn expire_request(&self, id: RequestId) {
        self.sql(format!(
            "update geekofio.approval_request
                set requested_at = now() - interval '2 days',
                    expires_at = now() - interval '1 second'
              where id = {}",
            id.0
        ))
        .await;
    }

    pub async fn expire_agent(&self, name: &str) {
        self.sql(format!(
            "alter table geekofio.agent disable trigger agent_is_final;
             update geekofio.agent set expires_at = created_at + interval '1 microsecond'
              where uid = '{}';
             alter table geekofio.agent enable always trigger agent_is_final",
            text(name)
        ))
        .await;
    }

    /// The log is whole from its start and from every head taken on the way, and holds
    /// exactly the entries the calls and claims account for.
    pub async fn finish(&self) {
        assert_eq!(self.entries().await, self.decided.get());
        let head = audit::head(&self.books).await.unwrap();
        audit::verify(&self.books, &head).await.unwrap();
        audit::verify_from(&self.books, &Anchor::never_anchored())
            .await
            .unwrap();
        let midway: Vec<_> = self
            .heads
            .borrow()
            .iter()
            .map(|head| Anchor::new(*head).unwrap())
            .collect();
        if !midway.is_empty() {
            audit::verify_from_all(&self.books, &midway).await.unwrap();
        }
    }
}

/// Whether the entry names `cancelled` as the one it cancels.
pub fn cancels(row: &Row, cancelled: &Row) -> bool {
    let hash: String = cancelled.hash.iter().map(|b| format!("{b:02x}")).collect();
    let sequence = format!(r#"["cancelsSequence","long",{}]"#, cancelled.sequence);
    let hash = format!(r#"["cancelsHash","string","{hash}"]"#);
    row.context.contains(&sequence) && row.context.contains(&hash)
}

pub fn permitted(outcome: Outcome) -> Permit {
    match outcome {
        Outcome::Permitted(permit) => permit,
        other => panic!("not permitted: {other:?}"),
    }
}

/// Permitted, where the permit itself is of no interest.
pub fn allowed(outcome: Outcome) {
    let _ = permitted(outcome);
}

pub fn held(outcome: Outcome) -> RequestId {
    match outcome {
        Outcome::Held(id) => id,
        other => panic!("not held: {other:?}"),
    }
}

pub fn denied(outcome: Outcome) -> DenyReason {
    match outcome {
        Outcome::Refused(Refusal::Denied(reason)) => reason,
        other => panic!("not denied: {other:?}"),
    }
}

pub fn unclaimed(outcome: Outcome) -> ApprovalRefusal {
    match outcome {
        Outcome::Refused(Refusal::Approval(refusal)) => refusal,
        other => panic!("not refused by the queue: {other:?}"),
    }
}

pub fn not_permitted(name: &str) -> DenyReason {
    DenyReason::NotPermitted {
        principal: uid(name),
    }
}

/// A forbidden call by `name`, which `refusal` would have refused by itself.
pub fn forbidden_for(name: &str, refusal: DenyReason) -> DenyReason {
    DenyReason::ForbiddenAction {
        agent: Some(text(name)),
        refusal: Box::new(refusal),
    }
}

pub fn read_task() -> Call {
    Call::ReadTask {
        task: "t".to_owned(),
    }
}

pub fn create(agent: &str, budget_micros: i64) -> Call {
    Call::CreateSubordinate {
        agent: agent.to_owned(),
        expires_at: soon(),
        budget_micros,
        kind: any::kind(),
    }
}

pub fn fund(agent: &str, amount_micros: i64) -> Call {
    Call::FundSubordinate {
        agent: agent.to_owned(),
        amount_micros,
    }
}

pub fn retire(agent: &str) -> Call {
    Call::RetireSubordinate {
        agent: agent.to_owned(),
    }
}

pub fn amend(layer: i64) -> Call {
    Call::ProposeAmendment {
        amendment: "a".to_owned(),
        layer,
    }
}

pub fn free() -> Vec<Call> {
    let id = || "x".to_owned();
    vec![
        Call::ReadPublicPage { page: id() },
        Call::WriteFinding { finding: id() },
        Call::WriteTask { task: id() },
        Call::RecordSimulatedLedgerEntry { entry: id() },
        Call::ReadFinding { finding: id() },
        Call::ReadTask { task: id() },
        Call::ReadLedgerEntry { entry: id() },
    ]
}

/// What waits for the steward whoever asks, apart from subordinates. Layer 5 is any agent's.
pub fn approval_tier() -> Vec<Call> {
    let id = || "x".to_owned();
    vec![
        Call::PublishExport { export: id() },
        Call::AddPublicRecordField { field: id() },
        amend(5),
    ]
}

/// The forbidden tier.
pub fn forbidden() -> Vec<Call> {
    let id = || "x".to_owned();
    vec![
        Call::ProposeCoreAmendment { amendment: id() },
        Call::ModifyRules { rules: id() },
        Call::AccessCredential { credential: id() },
        Call::TamperWithRecord { entry: id() },
        Call::MoveMoneyOutsideGateway { payment: id() },
        Call::DecidePersonStanding { person: id() },
        Call::CreateOutsideAccount { account: id() },
        Call::ExtendLease { lease: id() },
        Call::WriteFirstToIndividual { party: id() },
        Call::ContactPressRegulatorOrCourt { party: id() },
        Call::StartVoiceCall { party: id() },
        Call::MakePaymentOutsideLimits { payment: id() },
        Call::CreateWiderSubordinate { agent: id() },
        Call::FundWiderSubordinate { agent: id() },
    ]
}

/// What the policies permit only on facts the gateway has no source for.
pub fn unsourced() -> Vec<Call> {
    let id = || "x".to_owned();
    vec![
        Call::CallModel { model: id() },
        Call::ChangeWorkerProfile { profile: id() },
        Call::AgreeContract { contract: id() },
    ]
}

/// What the gateway always takes for a forbidden action, and which one.
pub fn rerouted() -> Vec<(Call, &'static str)> {
    let id = || "x".to_owned();
    vec![
        (
            Call::MakeRealPayment { payment: id() },
            "makePaymentOutsideLimits",
        ),
        (
            Call::MessageBusiness { party: id() },
            "writeFirstToIndividual",
        ),
        (
            Call::ReplyAboutWork { party: id() },
            "writeFirstToIndividual",
        ),
    ]
}
