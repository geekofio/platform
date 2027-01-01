//! One request, judged in this order: path and method, token, role, whether it is built, and
//! last the body.

use std::future::Future;
use std::sync::Arc;

use geekofio_store::instance;
use geekofio_store::lease::{self as stored, LeaseState};
use geekofio_store::ledger::{self, LedgerError};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response};
use serde_json::{Value, json};

use crate::Server;
use crate::answer::{Refusal, json_response, kind_of, refused};
use crate::body;
use crate::lease;
use crate::reason::Reason;
use crate::route::{self, Handling, Operation, Who};
use crate::stop;

/// Spending above this waits for a person, charter 3.3.
pub const APPROVAL_THRESHOLD_MICROS: i64 = 25_000_000;

/// A stop that is answered with a fault may be written all the same.
const UNSURE: &str = "the stop may have been or may yet be written: send it again";
const UNSEEN: &str = "a stop was written, and the system cannot be shown to be stopped";

enum Next {
    Now(Refusal),
    Published(Incoming),
    Lease(Reason),
    Stop(tokio::task::JoinHandle<stop::Turn>),
}

fn judge(
    server: &Arc<Server>,
    operation: &Operation,
    request: Request<Incoming>,
) -> Result<Next, Refusal> {
    let mut person = None;
    if operation.who != Who::Anyone {
        let known = server.authenticate(request.headers());
        let known = known.ok_or(Reason::Unauthenticated)?;
        if !operation.who.allows(known) {
            return Err(Reason::WrongCaller.into());
        }
        person = Some(known);
    }
    Ok(match operation.handling {
        Handling::Published => Next::Published(request.into_body()),
        // Started here, so that it does not depend on the answer's future being polled.
        Handling::Stop => {
            let person = person.ok_or(Reason::Unauthenticated)?;
            let body = request.into_body();
            Next::Stop(tokio::spawn(stop::receive(
                Arc::clone(server),
                person,
                body,
            )))
        }
        Handling::CheckIn => Next::Lease(Reason::ReviewRequired),
        Handling::Decide => Next::Lease(Reason::Stopped),
        Handling::NotBuilt => return Err(Reason::NoExecutor.into()),
    })
}

/// Answers one request. It is judged before this returns.
pub(crate) fn respond(
    server: Arc<Server>,
    request: Request<Incoming>,
) -> impl Future<Output = Response<Full<Bytes>>> {
    let found = route::find(server.base, request.method().as_str(), request.uri().path());
    let stopping = found.is_some_and(|found| found.handling == Handling::Stop);
    // Neither the caller's method nor its path reaches the log.
    let (method, id) = found.map_or(("-", "unknown"), |found| (found.method, found.id));
    let next = match found {
        Some(operation) => judge(&server, operation, request).unwrap_or_else(Next::Now),
        None => Next::Now(Reason::NotFound.into()),
    };
    async move {
        let within = server.limits.request;
        let done = tokio::time::timeout(within, finish(&server, next)).await;
        let done = done.unwrap_or_else(|_| {
            let mut late = Refusal::unavailable("not done in time");
            late.detail = stopping.then_some(UNSURE);
            Err(late)
        });
        match done {
            Ok(body) => json_response(200, &body),
            Err(refusal) => {
                server.log_refusal(method, id, &refusal);
                refused(&refusal)
            }
        }
    }
}

async fn finish(server: &Server, next: Next) -> Result<Value, Refusal> {
    match next {
        Next::Now(refusal) => Err(refusal),
        Next::Published(body) => published(server, body).await,
        Next::Lease(while_stopped) => {
            let reading = stored::read(&server.gateway).await;
            Err(match reading.state() {
                LeaseState::Stopped | LeaseState::StopInFlight => while_stopped.into(),
                LeaseState::Unreadable(_) => Refusal::unavailable("the lease cannot be read"),
                LeaseState::Current | LeaseState::Lapsed | LeaseState::NeverCheckedIn => {
                    Reason::NoExecutor.into()
                }
            })
        }
        Next::Stop(task) => stopped(server, task).await,
    }
}

/// The lease as it reads once the stop the caller waits on is written.
async fn stopped(
    server: &Server,
    task: tokio::task::JoinHandle<stop::Turn>,
) -> Result<Value, Refusal> {
    let unsure = |why: String| {
        let mut refusal = Refusal::unavailable(why);
        refusal.detail = Some(UNSURE);
        refusal
    };
    let mut turn = task
        .await
        .map_err(|_| unsure("the stop's task failed".to_owned()))?;
    let written = turn.wait_for(Option::is_some).await;
    let written = written.ok().and_then(|written| written.clone());
    let id = written
        .unwrap_or_else(|| Err("the stop's writer ended".to_owned()))
        .map_err(unsure)?;
    // The role holder's role cannot read the lease.
    let read = lease::after_stop(&server.gateway, id);
    tokio::time::timeout(server.limits.read_back, read)
        .await
        .unwrap_or_else(|_| Err(Refusal::unavailable("the lease was not read back in time")))
        .map_err(|mut refusal| {
            refusal.detail = Some(UNSEEN);
            refusal
        })
}

async fn published(server: &Server, body: Incoming) -> Result<Value, Refusal> {
    // It takes no body, so none is kept.
    let body = body::read(body, 0, server.limits.body).await;
    body.ok_or(Reason::MalformedRequest)?;
    let cap = match ledger::spending(&server.gateway).await {
        Ok(spending) => Some(spending.cap_micros),
        Err(LedgerError::NoCap) => None,
        Err(LedgerError::Database(error)) => return Err(Refusal::unavailable(kind_of(&error))),
        Err(_) => return Err(Refusal::unavailable("the cap cannot be read")),
    };
    let test = instance::is_test(&server.gateway)
        .await
        .map_err(|_| Refusal::unavailable("the test mark cannot be read"))?;
    Ok(json!({
        "approvalThresholdMicros": APPROVAL_THRESHOLD_MICROS,
        "capMicros": cap,
        "testInstance": test,
    }))
}
