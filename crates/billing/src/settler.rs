//! One thread, with a runtime and a database connection of its own, writes every settlement.
//! A settlement handed to it is written whether or not anyone is left to hear of it, and a
//! callback that has no runtime, or is running one down, can wait for it.

use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use geekofio_store::reservation::{self, Charge, ReservationError, ReservationId, Settled};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::sync::oneshot;

/// The tries at one settlement, and the pause before each further one.
const PAUSES: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(500)];
/// The longest one try may take, past which the connection is taken to be stuck.
const ATTEMPT: Duration = Duration::from_secs(20);

/// How the settlement thread reaches the database.
pub struct Settlement {
    /// What each new connection does first. The thread keeps one connection.
    pub pool: PgPoolOptions,
    pub connect: PgConnectOptions,
    /// How long a caller, or the callback of one that left, waits to hear of the write.
    pub patience: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("the settlement thread did not start")]
    Thread,
    #[error("the settlement connection could not be opened: {0}")]
    Database(#[source] sqlx::Error),
}

/// Whether a charge is known to be in the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Record {
    Settled(Settled),
    /// Not known to be written. The reservation counts as spent until it is.
    Unconfirmed,
}

/// Charges above their reservation that could not be written. The ledger is short by
/// `micro_usd`, the part above the reservations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Shortfall {
    pub calls: u64,
    pub micro_usd: u64,
}

struct Job {
    id: ReservationId,
    reserved: u64,
    charge: Charge,
    done: Box<dyn FnOnce(Record) + Send>,
}

#[derive(Clone)]
pub(crate) struct Settler {
    jobs: mpsc::Sender<Job>,
    short: Arc<Mutex<Shortfall>>,
    patience: Duration,
}

impl Settler {
    pub(crate) async fn start(settlement: Settlement) -> Result<Self, StartError> {
        let Settlement {
            pool,
            connect,
            patience,
        } = settlement;
        let (jobs, taken) = mpsc::channel();
        let (ready, started) = oneshot::channel();
        let short = Arc::new(Mutex::new(Shortfall::default()));
        let lost = short.clone();
        std::thread::Builder::new()
            .name("settlement".to_owned())
            .spawn(move || run(pool.max_connections(1), connect, taken, ready, &lost))
            .map_err(|_| StartError::Thread)?;
        started.await.map_err(|_| StartError::Thread)??;
        Ok(Self {
            jobs,
            short,
            patience,
        })
    }

    pub(crate) fn shortfall(&self) -> Shortfall {
        *self.short.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hands the charge over at once and waits for it to be written.
    pub(crate) fn settle(
        &self,
        id: ReservationId,
        reserved: u64,
        charge: Charge,
    ) -> impl Future<Output = Record> + use<> {
        let (heard, written) = oneshot::channel();
        self.hand_over(Job {
            id,
            reserved,
            charge,
            done: Box::new(move |record| {
                // Nobody is left to hear it if the caller has gone.
                let _ = heard.send(record);
            }),
        });
        let patience = self.patience;
        async move {
            let answer = tokio::time::timeout(patience, written).await;
            answer
                .ok()
                .and_then(Result::ok)
                .unwrap_or(Record::Unconfirmed)
        }
    }

    /// `settle` for a thread that may have no runtime.
    pub(crate) fn settle_blocking(&self, id: ReservationId, reserved: u64, charge: Charge) {
        let (heard, written) = mpsc::sync_channel(1);
        self.hand_over(Job {
            id,
            reserved,
            charge,
            done: Box::new(move |record| {
                let _ = heard.send(record);
            }),
        });
        if !matches!(written.recv_timeout(self.patience), Ok(Record::Settled(_))) {
            tracing::error!(
                reservation = id.0,
                "an abandoned call's settlement is not confirmed, and its reservation may stay open"
            );
        }
    }

    fn hand_over(&self, job: Job) {
        if let Err(mpsc::SendError(job)) = self.jobs.send(job) {
            lose(&self.short, &job);
            (job.done)(Record::Unconfirmed);
        }
    }
}

fn lose(short: &Mutex<Shortfall>, job: &Job) {
    let charged = u64::try_from(job.charge.micro_usd).unwrap_or(0);
    let above = charged.saturating_sub(job.reserved);
    tracing::error!(
        reservation = job.id.0,
        micro_usd = charged,
        above_reservation = above,
        "a settlement was not written"
    );
    if above > 0 {
        let mut short = short.lock().unwrap_or_else(PoisonError::into_inner);
        short.calls = short.calls.saturating_add(1);
        short.micro_usd = short.micro_usd.saturating_add(above);
    }
}

fn run(
    options: PgPoolOptions,
    connect: PgConnectOptions,
    jobs: mpsc::Receiver<Job>,
    ready: oneshot::Sender<Result<(), StartError>>,
    short: &Mutex<Shortfall>,
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let Ok(runtime) = runtime else {
        drop(ready.send(Err(StartError::Thread)));
        return;
    };
    let pool = match runtime.block_on(options.connect_with(connect)) {
        Ok(pool) => pool,
        Err(error) => {
            drop(ready.send(Err(StartError::Database(error))));
            return;
        }
    };
    drop(ready.send(Ok(())));
    for job in jobs {
        let record = runtime.block_on(write(&pool, job.id, &job.charge));
        if record == Record::Unconfirmed {
            lose(short, &job);
        }
        (job.done)(record);
    }
}

async fn write(pool: &PgPool, id: ReservationId, charge: &Charge) -> Record {
    let mut pauses = PAUSES.into_iter();
    let mut tried = false;
    loop {
        let settling = reservation::settle(pool, id, charge);
        match tokio::time::timeout(ATTEMPT, settling).await {
            Ok(Ok(settled)) => {
                flag(id, charge, settled);
                return Record::Settled(settled);
            }
            // Only this thread settles, so an earlier try committed and its answer was lost.
            Ok(Err(ReservationError::AlreadySettled)) if tried => {
                return Record::Settled(Settled::default());
            }
            Ok(Err(ReservationError::AlreadySettled | ReservationError::Unknown)) => {
                return Record::Unconfirmed;
            }
            Ok(Err(error)) => tracing::warn!(reservation = id.0, %error, "a settlement failed"),
            Err(_) => tracing::warn!(reservation = id.0, "a settlement timed out"),
        }
        let Some(pause) = pauses.next() else {
            return Record::Unconfirmed;
        };
        tried = true;
        tokio::time::sleep(pause).await;
    }
}

fn flag(id: ReservationId, charge: &Charge, settled: Settled) {
    if settled != Settled::default() {
        tracing::error!(
            reservation = id.0,
            micro_usd = charge.micro_usd,
            over_reservation = settled.over_reservation,
            over_cap = settled.over_cap,
            over_balance = settled.over_balance,
            "a model call cost more than the room held for it"
        );
    }
}
