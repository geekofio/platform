//! One thread, with a runtime and a database connection of its own, writes what every call was
//! billed. A charge handed to it is tried until the ledger takes it, whether or not anyone is
//! left to hear of it, and a callback that has no runtime, or is running one down, can wait.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use geekofio_store::reservation::{self, Added, Charge, ReservationId, Settled};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

const FIRST_PAUSE: Duration = Duration::from_millis(100);
/// The pause doubles after each failed try, up to this.
const LONGEST_PAUSE: Duration = Duration::from_secs(5);
/// The longest one try may take, past which the connection is taken to be stuck.
const ATTEMPT: Duration = Duration::from_secs(20);

/// How the settlement thread reaches the database.
pub struct Settlement {
    /// What each new connection does first. The thread keeps one connection.
    pub pool: PgPoolOptions,
    pub connect: PgConnectOptions,
    /// How long a caller, or the callback of one that left, waits to hear of the write. The
    /// callback blocks the runtime thread it is on for that long. On a current-thread runtime
    /// nothing else runs meanwhile, so a reservation in progress there sits idle in its
    /// transaction. The server ends such a session after three seconds, which frees the lock
    /// for the write, and that call is refused with nothing sent.
    pub patience: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("the settlement thread did not start")]
    Thread,
    #[error("the settlement connection could not be opened: {0}")]
    Database(#[source] sqlx::Error),
}

/// Whether the ledger is known to hold a call's charge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Record {
    /// It holds at least the charge.
    Settled(Settled),
    /// Not yet. It is still being tried, and the reservation counts as spent until it is.
    Unconfirmed,
}

/// Charges not yet written: every one above its reservation, and every other that has failed
/// a try. While there is any, nothing more is sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unwritten {
    pub calls: u64,
    /// The part of them above their reservations, which no open reservation counts.
    pub above_reservation_micro_usd: u64,
}

struct Job {
    id: ReservationId,
    reserved: u64,
    charge: Charge,
    counted: bool,
    done: Box<dyn FnOnce(Settled) + Send>,
}

impl Job {
    fn charged(&self) -> u64 {
        u64::try_from(self.charge.micro_usd).unwrap_or(0)
    }

    fn above(&self) -> u64 {
        self.charged().saturating_sub(self.reserved)
    }
}

#[derive(Default)]
struct Tally(Mutex<Unwritten>);

impl Tally {
    fn read(&self) -> MutexGuard<'_, Unwritten> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn count(&self, job: &mut Job) {
        if job.counted {
            return;
        }
        job.counted = true;
        let mut held = self.read();
        held.calls = held.calls.saturating_add(1);
        held.above_reservation_micro_usd =
            held.above_reservation_micro_usd.saturating_add(job.above());
    }

    fn clear(&self, job: &Job) {
        if !job.counted {
            return;
        }
        let mut held = self.read();
        held.calls = held.calls.saturating_sub(1);
        held.above_reservation_micro_usd =
            held.above_reservation_micro_usd.saturating_sub(job.above());
    }
}

#[derive(Clone)]
pub(crate) struct Settler {
    jobs: mpsc::Sender<Job>,
    tally: Arc<Tally>,
    patience: Duration,
}

/// The thread, which ends once every [`Settler`] is dropped and nothing is left to write.
pub(crate) struct Writer {
    finished: oneshot::Receiver<()>,
    thread: JoinHandle<()>,
    tally: Arc<Tally>,
}

impl Writer {
    /// Waits up to `limit` for the thread to end, and says what is unwritten if it does not.
    pub(crate) async fn join(self, limit: Duration) -> Result<(), Unwritten> {
        let unwritten = || *self.tally.read();
        // Joined only once it has said it is done, since a join has no limit of its own.
        match tokio::time::timeout(limit, self.finished).await {
            Ok(Ok(())) => self.thread.join().map_err(|_| unwritten()),
            _ => Err(unwritten()),
        }
    }
}

impl Settler {
    pub(crate) async fn start(settlement: Settlement) -> Result<(Self, Writer), StartError> {
        let Settlement {
            pool,
            connect,
            patience,
        } = settlement;
        let (jobs, taken) = mpsc::channel();
        let (ready, started) = oneshot::channel();
        let (finish, finished) = oneshot::channel();
        let tally = Arc::new(Tally::default());
        let kept = tally.clone();
        let thread = std::thread::Builder::new()
            .name("settlement".to_owned())
            .spawn(move || {
                run(pool.max_connections(1), connect, &taken, ready, &kept);
                let _ = finish.send(());
            })
            .map_err(|_| StartError::Thread)?;
        started.await.map_err(|_| StartError::Thread)??;
        let writer = Writer {
            finished,
            thread,
            tally: tally.clone(),
        };
        let settler = Self {
            jobs,
            tally,
            patience,
        };
        Ok((settler, writer))
    }

    pub(crate) fn unwritten(&self) -> Unwritten {
        *self.tally.read()
    }

    /// Hands the charge over at once and waits for it to be written.
    pub(crate) fn settle(
        &self,
        id: ReservationId,
        reserved: u64,
        charge: Charge,
    ) -> impl Future<Output = Record> + use<> {
        let (heard, written) = oneshot::channel();
        self.hand_over(id, reserved, charge, move |settled| {
            // Nobody is left to hear it if the caller has gone.
            let _ = heard.send(settled);
        });
        let patience = self.patience;
        async move {
            match tokio::time::timeout(patience, written).await {
                Ok(Ok(settled)) => Record::Settled(settled),
                _ => Record::Unconfirmed,
            }
        }
    }

    /// `settle` for a thread that may have no runtime.
    pub(crate) fn settle_blocking(&self, id: ReservationId, reserved: u64, charge: Charge) {
        let (heard, written) = mpsc::sync_channel(1);
        self.hand_over(id, reserved, charge, move |settled| {
            let _ = heard.send(settled);
        });
        if written.recv_timeout(self.patience).is_err() {
            tracing::error!(
                reservation = id.0,
                "an abandoned call's settlement is not confirmed yet"
            );
        }
    }

    fn hand_over(
        &self,
        id: ReservationId,
        reserved: u64,
        charge: Charge,
        done: impl FnOnce(Settled) + Send + 'static,
    ) {
        let mut job = Job {
            id,
            reserved,
            charge,
            counted: false,
            done: Box::new(done),
        };
        if job.above() > 0 {
            self.tally.count(&mut job);
        }
        if let Err(mpsc::SendError(mut job)) = self.jobs.send(job) {
            if job.charged() > 0 {
                self.tally.count(&mut job);
            }
            tracing::error!(
                reservation = job.id.0,
                micro_usd = job.charge.micro_usd,
                "the settlement thread is gone, and a charge is not written"
            );
        }
    }
}

struct Waiting {
    job: Job,
    due: Instant,
    pause: Duration,
}

struct Ledger<'a> {
    runtime: Runtime,
    pool: PgPool,
    tally: &'a Tally,
}

impl Ledger<'_> {
    /// Tries one job, and keeps it for later if the ledger did not take it.
    fn attempt(&self, mut job: Job, pause: Duration, waiting: &mut Vec<Waiting>) {
        let written = catch_unwind(AssertUnwindSafe(|| {
            self.runtime
                .block_on(write(&self.pool, job.id, &job.charge))
        }));
        if let Ok(Some((settled, added))) = written {
            self.tally.clear(&job);
            quietly(|| flag(job.id, &job.charge, settled, added));
            (job.done)(settled);
            return;
        }
        if job.charged() > 0 {
            self.tally.count(&mut job);
        }
        quietly(|| {
            tracing::warn!(
                reservation = job.id.0,
                micro_usd = job.charge.micro_usd,
                "a charge is not written, and will be tried again"
            );
        });
        waiting.push(Waiting {
            job,
            due: Instant::now() + pause,
            pause: pause.saturating_mul(2).min(LONGEST_PAUSE),
        });
    }
}

fn run(
    options: PgPoolOptions,
    connect: PgConnectOptions,
    jobs: &mpsc::Receiver<Job>,
    ready: oneshot::Sender<Result<(), StartError>>,
    tally: &Tally,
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
    let ledger = Ledger {
        runtime,
        pool,
        tally,
    };
    let mut waiting: Vec<Waiting> = Vec::new();
    let mut open = true;
    while open || !waiting.is_empty() {
        let next = waiting.iter().map(|one| one.due).min();
        let wait = next.map(|due| due.saturating_duration_since(Instant::now()));
        let taken = match wait {
            Some(wait) => jobs.recv_timeout(wait),
            None => jobs.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match taken {
            Ok(job) => ledger.attempt(job, FIRST_PAUSE, &mut waiting),
            // With no one left to hand a job over, the wait is slept out.
            Err(RecvTimeoutError::Disconnected) => {
                open = false;
                std::thread::sleep(wait.unwrap_or_default());
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        let now = Instant::now();
        let (due, later): (Vec<_>, Vec<_>) = waiting.into_iter().partition(|one| one.due <= now);
        waiting = later;
        for one in due {
            ledger.attempt(one.job, one.pause, &mut waiting);
        }
    }
}

/// Logs on the settlement thread, which a subscriber that panics must not end.
fn quietly(log: impl FnOnce()) {
    drop(catch_unwind(AssertUnwindSafe(log)));
}

async fn write(pool: &PgPool, id: ReservationId, charge: &Charge) -> Option<(Settled, Added)> {
    let writing = reservation::record(pool, id, charge);
    match tokio::time::timeout(ATTEMPT, writing).await {
        Ok(Ok(written)) => Some(written),
        Ok(Err(error)) => {
            tracing::warn!(reservation = id.0, %error, "a settlement failed");
            None
        }
        Err(_) => {
            tracing::warn!(reservation = id.0, "a settlement timed out");
            None
        }
    }
}

/// Says so when this write put cost in the ledger that nothing was holding room for.
fn flag(id: ReservationId, charge: &Charge, settled: Settled, added: Added) {
    let unheld = match added {
        Added::Nothing => false,
        Added::Settlement => settled.over_reservation,
        Added::Excess => true,
    };
    if unheld && settled != Settled::default() {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A settler whose thread has ended, so that nothing takes its jobs.
    fn dead() -> Settler {
        let (jobs, taken) = mpsc::channel();
        drop(taken);
        Settler {
            jobs,
            tally: Arc::default(),
            patience: Duration::from_secs(60),
        }
    }

    fn charge(micro_usd: i64) -> Charge {
        Charge {
            micro_usd,
            model: None,
            tokens: None,
        }
    }

    /// Before any try has been made, while the job is still queued.
    #[test]
    fn a_charge_above_its_reservation_counts_from_the_moment_it_is_handed_over() {
        let (jobs, _queued) = mpsc::channel();
        let settler = Settler { jobs, ..dead() };

        settler.hand_over(ReservationId(1), 10, charge(10), |_| {});
        assert_eq!(settler.unwritten(), Unwritten::default());
        settler.hand_over(ReservationId(2), 10, charge(11), |_| {});

        let unwritten = Unwritten {
            calls: 1,
            above_reservation_micro_usd: 1,
        };
        assert_eq!(settler.unwritten(), unwritten);
    }

    #[test]
    fn a_charge_nothing_can_take_is_counted_as_unwritten() {
        let settler = dead();
        let started = Instant::now();

        // A release owes nothing.
        settler.settle_blocking(ReservationId(3), 10, charge(0));
        assert_eq!(settler.unwritten(), Unwritten::default());
        settler.settle_blocking(ReservationId(1), 10, charge(25));
        settler.settle_blocking(ReservationId(2), 10, charge(4));

        let unwritten = Unwritten {
            calls: 2,
            above_reservation_micro_usd: 15,
        };
        assert_eq!(settler.unwritten(), unwritten);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_waiting_caller_hears_at_once_that_nothing_will_write() {
        let settler = dead();
        let started = Instant::now();

        let record = settler.settle(ReservationId(1), 10, charge(25)).await;

        assert_eq!(record, Record::Unconfirmed);
        assert_eq!(settler.unwritten().calls, 1);
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
