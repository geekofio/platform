//! Whoever holds a role stops the system, and nothing in the request's body refuses it.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use common::proxy::Proxy;
use common::*;
use geekofio_server::auth::Person;
use geekofio_server::{Server, start};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, Pending};
use geekofio_store::lease::{self, LeaseState};
use geekofio_store::{stop, text};
use sqlx::PgPool;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const STOP: &str = "/v0/steward/stop";

async fn marked(pool: &PgPool) -> Store {
    let store = Store::new(pool, true).await;
    store.check_in().await;
    store
}

async fn running(store: &Store) -> Running {
    serve(store.people_server(Some(people())).await).await
}

async fn assert_stopped(store: &Store) {
    let reading = lease::read(&store.gateway).await;
    assert!(
        matches!(reading.state(), LeaseState::Stopped),
        "{reading:?}"
    );
}

/// The latest stop's note, as the steward reads it.
async fn note(store: &Store) -> Option<String> {
    let latest = stop::latest(&store.steward).await.unwrap().unwrap();
    match latest.note {
        Some(note) => text::read(&store.steward, note.text).await.unwrap(),
        None => None,
    }
}

/// The instant an RFC 3339 time gives, to the microsecond, as the database keeps it.
async fn micros(pool: &PgPool, time: &str) -> i64 {
    sqlx::query_scalar("select (extract(epoch from $1::timestamptz) * 1000000)::int8")
        .bind(time)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn either_person_stops_and_the_answer_is_the_stopped_lease(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let expiry = lease::expiry(&store.gateway).await.unwrap().unwrap();
    let expiry = expiry.duration_since(SystemTime::UNIX_EPOCH).unwrap();
    let request = store.file_request().await;
    let pending = approval::pending(&store.steward).await.unwrap();
    let Pending::Intact(filed) = &pending[0] else {
        panic!("{pending:?}");
    };
    let digest = filed.digest;

    for (made, token) in [(1, ROLE_HOLDER), (2, LEASE_HOLDER)] {
        let answer = send(server.address, "POST", STOP, Some(token), b"").await;

        assert_eq!(answer.status, 200, "{answer:?}");
        let body = &answer.body;
        assert_eq!(body["state"], "stopped");
        let given = micros(&pool, body["expiresAt"].as_str().unwrap()).await;
        assert_eq!(u128::try_from(given).unwrap(), expiry.as_micros());
        let latest = stop::latest(&store.steward).await.unwrap().unwrap();
        assert_eq!(body["stop"]["id"], latest.id.0.to_string());
        assert_eq!(body["stop"]["resumedAt"], serde_json::Value::Null);
        assert_eq!(body["stop"].as_object().unwrap().len(), 3);
        let stopped_at = micros(&pool, body["stop"]["stoppedAt"].as_str().unwrap()).await;
        let now = micros(&pool, body["now"].as_str().unwrap()).await;
        assert!(stopped_at <= now && now - stopped_at < 10_000_000);
        // The lease holder's stop too is written as a role holder's.
        assert_eq!(store.stops().await, vec!["geekofio_role_holder"; made]);
        assert_stopped(&store).await;
    }

    let decided = approval::decide(&store.steward, request, true, &digest).await;
    assert!(
        matches!(decided, Err(StoreError::ApprovalEnded)),
        "{decided:?}"
    );
    assert_eq!(server.logged(), [""; 0]);
}

#[sqlx::test(migrations = false)]
async fn a_store_nobody_has_checked_in_to_has_no_expiry(pool: PgPool) {
    let store = Store::new(&pool, true).await;
    let server = running(&store).await;
    let answer = send(server.address, "POST", STOP, Some(ROLE_HOLDER), b"").await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(answer.body["state"], "stopped");
    assert_eq!(answer.body["expiresAt"], serde_json::Value::Null);
}

#[sqlx::test(migrations = false)]
async fn no_body_and_no_header_of_a_caller_gets_a_stop_refused(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let long = "x".repeat(10_000);
    let cut = "x".repeat(500);
    let oversized = format!(r#"{{"note":"{}"}}"#, "y".repeat(100_000));
    let nested = "[".repeat(60_000);
    let cases: [(&str, String, Option<&str>); 11] = [
        ("no body", String::new(), None),
        ("junk", "not json {".to_owned(), None),
        ("nested", nested, None),
        ("not an object", "[1]".to_owned(), None),
        ("a number for a note", r#"{"note":7}"#.to_owned(), None),
        ("a blank note", r#"{"note":" "}"#.to_owned(), None),
        (
            "control characters",
            "{\"note\":\"a\\u0000b\\nc\"}".to_owned(),
            None,
        ),
        ("oversized", oversized, None),
        ("a long note", format!(r#"{{"note":"{long}"}}"#), Some(&cut)),
        (
            "a long note of wide characters",
            format!(r#"{{"note":"{}"}}"#, "\u{1f980}".repeat(600)),
            None,
        ),
        (
            "a note",
            r#"{"note":"drill","other":1}"#.to_owned(),
            Some("drill"),
        ),
    ];
    for (made, (name, body, kept)) in cases.iter().enumerate() {
        let token = Some(ROLE_HOLDER);
        let answer = send(server.address, "POST", STOP, token, body.as_bytes()).await;
        assert_eq!(answer.status, 200, "{name}: {answer:?}");
        assert_eq!(store.stops().await.len(), made + 1, "{name}");
        let note = note(&store).await;
        match *name {
            // Kept or not as the store judges the character, and cut either way.
            "a long note of wide characters" => {
                assert!(note.is_none_or(|note| note.chars().count() == 500));
            }
            _ => assert_eq!(note.as_deref(), *kept, "{name}"),
        }
    }

    let headers = ["Idempotency-Key: one", "Content-Type: text/plain"];
    for _ in 0..2 {
        let bytes = request("POST", STOP, Some(ROLE_HOLDER), &headers, b"");
        let answer = exchange(open(server.address, b"").await, &bytes).await;
        assert_eq!(answer.unwrap().status, 200);
    }
    assert_eq!(store.stops().await.len(), cases.len() + 2);
    assert_stopped(&store).await;
}

#[sqlx::test(migrations = false)]
async fn a_body_that_breaks_its_framing_does_not_hold_a_stop_back(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let chunked = ["Transfer-Encoding: chunked"];
    let mut bytes = request("POST", STOP, Some(ROLE_HOLDER), &chunked, b"");
    bytes.extend_from_slice(b"not a chunk size\r\n");
    let _ = exchange(open(server.address, b"").await, &bytes).await;
    until("stopped", async || store.stops().await.len() == 1).await;
}

#[sqlx::test(migrations = false)]
async fn a_body_slower_than_its_limit_is_dropped_and_the_stop_made(pool: PgPool) {
    let store = marked(&pool).await;
    let mut server: Server = store.people_server(Some(people())).await;
    server.limits.stop_note = Duration::from_millis(500);
    let server = serve(server).await;
    let length = ["Content-Length: 1000"];
    let head = request("POST", STOP, Some(ROLE_HOLDER), &length, b"");
    let mut stream = open(server.address, &head).await;
    for byte in br#"{"note":"slow"}"# {
        if stream.write_all(&[*byte]).await.is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let answer = answer(stream).await.unwrap();
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(note(&store).await, None);
    assert_stopped(&store).await;
}

#[sqlx::test(migrations = false)]
async fn a_caller_that_leaves_after_the_headers_has_still_stopped(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let length = ["Content-Length: 1000"];
    let head = request("POST", STOP, Some(ROLE_HOLDER), &length, b"");
    drop(open(server.address, &head).await);
    until("stopped", async || store.stops().await.len() == 1).await;
    assert_stopped(&store).await;
}

#[sqlx::test(migrations = false)]
async fn a_caller_that_leaves_while_the_write_waits_has_still_stopped(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let held = store.lock("geekofio.steward_stopping").await;
    let bytes = request("POST", STOP, Some(ROLE_HOLDER), &[], b"");
    let stream = open(server.address, &bytes).await;
    until("waiting", async || {
        store.waiting(&store.holder_login).await == 1
    })
    .await;
    drop(stream);
    // Long enough for the server to see the caller go.
    tokio::time::sleep(Duration::from_millis(300)).await;
    held.rollback().await.unwrap();
    until("stopped", async || store.stops().await.len() == 1).await;
}

#[sqlx::test(migrations = false)]
async fn a_burst_from_one_credential_makes_two_stops_and_answers_every_caller(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let held = store.lock("geekofio.steward_stopping").await;
    let bytes = request("POST", STOP, Some(ROLE_HOLDER), &[], b"");
    let mut streams = vec![open(server.address, &bytes).await];
    until("writing", async || {
        store.waiting(&store.holder_login).await == 1
    })
    .await;
    for _ in 0..20 {
        streams.push(open(server.address, &bytes).await);
    }
    waiting(&server, 20).await;
    let bytes = request("POST", STOP, Some(LEASE_HOLDER), &[], b"");
    streams.push(open(server.address, &bytes).await);
    until("two waiting", async || {
        store.waiting(&store.holder_login).await == 2
    })
    .await;
    held.rollback().await.unwrap();
    for stream in streams {
        let answer = answer(stream).await.unwrap();
        assert_eq!(answer.status, 200, "{answer:?}");
        assert_eq!(answer.body["state"], "stopped");
    }
    // The one that was being written, the one the twenty shared, and the other person's.
    assert_eq!(store.stops().await.len(), 3);
    assert_stopped(&store).await;
    // Nobody offered a note, so nothing is said of one.
    assert_eq!(server.logged(), [""; 0]);
}

#[sqlx::test(migrations = false)]
async fn a_stop_gets_through_after_the_database_has_dropped_the_connections(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    // So that the holder's pool has every connection it may.
    let held = store.lock("geekofio.steward_stopping").await;
    let mut streams = Vec::new();
    for token in [ROLE_HOLDER, LEASE_HOLDER] {
        let bytes = request("POST", STOP, Some(token), &[], b"");
        streams.push(open(server.address, &bytes).await);
    }
    until("two waiting", async || {
        store.waiting(&store.holder_login).await == 2
    })
    .await;
    held.rollback().await.unwrap();
    for stream in streams {
        assert_eq!(answer(stream).await.unwrap().status, 200);
    }
    for login in [&store.holder_login, &store.gateway_login] {
        sqlx::query(
            "select pg_terminate_backend(pid, 5000) from pg_stat_activity where usename = $1",
        )
        .bind(&login.name)
        .execute(&pool)
        .await
        .unwrap();
    }
    let token = Some(ROLE_HOLDER);
    let answer = send(server.address, "POST", STOP, token, b"").await;
    // The read that follows may meet a dead connection, and the stop is written all the same.
    assert!(matches!(answer.status, 200 | 503), "{answer:?}");
    assert_eq!(store.stops().await.len(), 3);
}

#[sqlx::test(migrations = false)]
async fn a_stop_that_cannot_be_written_is_unavailable(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    store
        .run("revoke insert (text_id, fingerprint) on geekofio.steward_stop from geekofio_role_holder")
        .await;
    let body = br#"{"note":"quiet words"}"#;
    let token = Some(ROLE_HOLDER);
    let answer = send(server.address, "POST", STOP, token, body).await;
    assert_eq!(answer.said(), (503, "unavailable"));
    assert_eq!(answer.body["detail"], UNSURE);
    assert_eq!(store.stops().await, [""; 0]);
    let logged = server.logged().join("\n");
    assert!(
        logged.contains("POST stop 503 unavailable: SQLSTATE 42501"),
        "{logged}"
    );
    // One try for each of the holder's three connections, and one more.
    let tries = logged.matches("a try at a stop failed").count();
    assert_eq!(tries, 4, "{logged}");
    for secret in [ROLE_HOLDER, &hex(ROLE_HOLDER), "quiet words"] {
        assert!(!logged.contains(secret), "{logged}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_lease_that_cannot_be_read_back_leaves_the_stop_written(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    store
        .run("revoke select on geekofio.steward_check_in from geekofio_gateway")
        .await;
    let token = Some(ROLE_HOLDER);
    let answer = send(server.address, "POST", STOP, token, b"").await;
    assert_eq!(answer.said(), (503, "unavailable"));
    assert_eq!(store.stops().await.len(), 1);
}

#[sqlx::test(migrations = false)]
async fn a_note_the_store_will_not_keep_is_said_in_the_log_without_its_words(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let token = Some(ROLE_HOLDER);
    let body = br#"{"note":"first\nsecond"}"#;
    let answer = send(server.address, "POST", STOP, token, body).await;
    assert_eq!(answer.status, 200);
    assert_eq!(server.logged(), ["a stop was written without its note"]);
}

#[sqlx::test(migrations = false)]
async fn a_shared_write_takes_the_first_note_that_comes(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let held = store.lock("geekofio.steward_stopping").await;
    let token = Some(ROLE_HOLDER);
    let mut streams = vec![open(server.address, &request("POST", STOP, token, &[], b"")).await];
    until("writing", async || {
        store.waiting(&store.holder_login).await == 1
    })
    .await;
    // The last offers none, and nothing is said of it.
    let bodies = [
        &b""[..],
        br#"{"note":"second"}"#,
        br#"{"note":"third"}"#,
        b"",
    ];
    for (callers, body) in (1..).zip(bodies) {
        let bytes = request("POST", STOP, token, &[], body);
        streams.push(open(server.address, &bytes).await);
        waiting(&server, callers).await;
    }
    held.rollback().await.unwrap();
    for stream in streams {
        assert_eq!(answer(stream).await.unwrap().status, 200);
    }
    assert_eq!(store.stops().await.len(), 2);
    assert_eq!(note(&store).await.as_deref(), Some("second"));
    assert_eq!(
        server.logged(),
        ["a stop shared another's write, so its note was not kept"]
    );
}

#[sqlx::test(migrations = false)]
async fn a_read_back_that_waits_holds_no_later_stop(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let _held = store.lock("geekofio.steward_check_in").await;
    let bytes = request("POST", STOP, Some(ROLE_HOLDER), &[], b"");
    let _first = open(server.address, &bytes).await;
    until("reading back", async || {
        store.waiting(&store.gateway_login).await == 1
    })
    .await;
    let _second = open(server.address, &bytes).await;
    until("stopped twice", async || store.stops().await.len() == 2).await;
    until("both reading back", async || {
        store.waiting(&store.gateway_login).await == 2
    })
    .await;
}

#[sqlx::test(migrations = false)]
async fn a_silent_gateway_connection_holds_no_later_stop(pool: PgPool) {
    let store = marked(&pool).await;
    let proxy = Proxy::before(&store.gateway_login).await;
    let (holder, gateway) = (&store.holder_login.url, proxy.url(&store.gateway_login));
    let mut server = start::people(holder, &gateway, None, Some(people()))
        .await
        .unwrap();
    server.limits.read_back = Duration::from_secs(1);
    let server = serve(server).await;
    let token = Some(ROLE_HOLDER);
    let answer = send(server.address, "POST", STOP, token, b"").await;
    assert_eq!(answer.status, 200, "{answer:?}");

    proxy.silence();
    let answer = send(server.address, "POST", STOP, token, b"").await;
    assert_eq!(answer.said(), (503, "unavailable"));
    assert_eq!(
        answer.body["detail"],
        "a stop was written, and the system cannot be shown to be stopped"
    );
    assert_eq!(store.stops().await.len(), 2);
    let answer = send(server.address, "POST", STOP, token, b"").await;
    assert_eq!(store.stops().await.len(), 3, "{answer:?}");
}

// Also what fails without a limit on each try: the first try on a silent connection never ends.
#[sqlx::test(migrations = false)]
async fn silent_holder_connections_keep_no_place_and_hold_no_stop_back(pool: PgPool) {
    let store = marked(&pool).await;
    let proxy = Proxy::before(&store.holder_login).await;
    let (holder, gateway) = (proxy.url(&store.holder_login), &store.gateway_login.url);
    let mut server = start::people(&holder, gateway, None, Some(people()))
        .await
        .unwrap();
    server.limits.stop_attempt = Duration::from_secs(1);
    let server = serve(server).await;
    // More rounds than the pool has places.
    for round in 1..=6 {
        let token = Some(ROLE_HOLDER);
        let answer = send(server.address, "POST", STOP, token, b"").await;
        assert_eq!(answer.status, 200, "round {round}: {:?}", server.logged());
        assert_eq!(store.stops().await.len(), round);
        proxy.silence();
    }
}

#[sqlx::test(migrations = false)]
async fn a_note_that_cannot_be_written_in_time_is_left_off_the_next_try(pool: PgPool) {
    let store = marked(&pool).await;
    let mut server = store.people_server(Some(people())).await;
    server.limits.stop_attempt = Duration::from_secs(1);
    let server = serve(server).await;
    let held = store.lock("geekofio.kept_text").await;
    let token = Some(ROLE_HOLDER);
    let answer = send(server.address, "POST", STOP, token, br#"{"note":"drill"}"#).await;
    held.rollback().await.unwrap();
    assert_eq!(answer.status, 200, "{:?}", server.logged());
    assert_eq!(
        server.logged(),
        [
            "a try at a stop failed: no answer in time",
            "a stop was written without its note"
        ]
    );
}

#[sqlx::test(migrations = false)]
async fn a_request_that_runs_out_of_time_leaves_its_stop_to_be_made(pool: PgPool) {
    let store = marked(&pool).await;
    let mut server = store.people_server(Some(people())).await;
    server.limits.request = Duration::from_millis(500);
    let server = serve(server).await;
    let held = store.lock("geekofio.steward_stopping").await;
    let token = Some(ROLE_HOLDER);
    let answer = send(server.address, "POST", STOP, token, b"").await;
    assert_eq!(answer.said(), (503, "unavailable"));
    assert_eq!(
        answer.body["detail"],
        "the stop may have been or may yet be written: send it again"
    );
    assert_eq!(store.stops().await, [""; 0]);
    held.rollback().await.unwrap();
    until("stopped", async || store.stops().await.len() == 1).await;
}

/// Row security that lets the gateway see only the stops `seen` admits.
async fn hide_stops(store: &Store, seen: &str) {
    let sql = format!(
        "alter table geekofio.steward_stop enable row level security;
         create policy others on geekofio.steward_stop
             to geekofio_role_holder, geekofio_steward using (true) with check (true);
         create policy gateway on geekofio.steward_stop
             for select to geekofio_gateway using ({seen})"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&store.owner)
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_read_back_that_does_not_show_the_stop_is_unavailable(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    hide_stops(&store, "false").await;
    let token = Some(ROLE_HOLDER);
    let answer = send(server.address, "POST", STOP, token, b"").await;
    assert_eq!(answer.said(), (503, "unavailable"), "{answer:?}");
    assert_eq!(store.stops().await.len(), 1);
}

#[sqlx::test(migrations = false)]
async fn a_read_back_that_shows_only_an_earlier_stop_is_unavailable(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let token = Some(ROLE_HOLDER);
    let first = send(server.address, "POST", STOP, token, b"").await;
    let id = first.body["stop"]["id"].as_str().unwrap();
    hide_stops(&store, &format!("id <= {id}")).await;
    let answer = send(server.address, "POST", STOP, token, b"").await;
    assert_eq!(answer.said(), (503, "unavailable"), "{answer:?}");
    assert_eq!(store.stops().await.len(), 2);
}

#[sqlx::test(migrations = false)]
async fn a_system_resumed_before_the_read_back_is_not_answered_as_stopped(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let held = store.lock("geekofio.steward_check_in").await;
    let bytes = request("POST", STOP, Some(ROLE_HOLDER), &[], b"");
    let stream = open(server.address, &bytes).await;
    until("reading back", async || {
        store.waiting(&store.gateway_login).await == 1
    })
    .await;
    let made = stop::latest(&store.steward).await.unwrap().unwrap();
    stop::resume(&store.steward, made.id, made.recorded, "reviewed")
        .await
        .unwrap();
    held.rollback().await.unwrap();
    let answer = answer(stream).await.unwrap();
    assert_eq!(answer.said(), (503, "unavailable"), "{answer:?}");
}

const UNSURE: &str = "the stop may have been or may yet be written: send it again";
const UNSEEN: &str = "a stop was written, and the system cannot be shown to be stopped";

/// A server whose log panics the first time it is given a line holding `at`, which is the one
/// way to make the code that logs it unwind.
async fn panicking(store: &Store, at: &'static str) -> Running {
    let mut server = store.people_server(Some(people())).await;
    let fired = AtomicBool::new(false);
    server.log = Arc::new(move |line| {
        if line.contains(at) && !fired.swap(true, Ordering::SeqCst) {
            panic!("the test's own panic");
        }
    });
    server.limits.request = Duration::from_secs(8);
    listening(server).await
}

async fn waiting(server: &Running, callers: usize) {
    until("queued", async || {
        server.server.callers_waiting(Person::RoleHolder) == callers
    })
    .await;
}

#[sqlx::test(migrations = false)]
async fn a_write_that_panics_leaves_the_queue_to_the_next_stop(pool: PgPool) {
    let store = marked(&pool).await;
    // Logged by the write itself, once its stop is made.
    let server = panicking(&store, "a stop was written without its note").await;
    let held = store.lock("geekofio.steward_stopping").await;
    let token = Some(ROLE_HOLDER);
    let bytes = request("POST", STOP, token, &[], br#"{"note":"two\nlines"}"#);
    let first = open(server.address, &bytes).await;
    until("writing", async || {
        store.waiting(&store.holder_login).await == 1
    })
    .await;
    let second = open(server.address, &request("POST", STOP, token, &[], b"")).await;
    waiting(&server, 1).await;
    held.rollback().await.unwrap();

    let first = answer(first).await.unwrap();
    assert_eq!(first.said(), (503, "unavailable"), "{first:?}");
    assert_eq!(first.body["detail"], UNSURE);
    // The one that waited behind it, and one that comes after.
    let second = answer(second).await.unwrap();
    assert_eq!(second.status, 200, "{second:?}");
    let third = send(server.address, "POST", STOP, token, b"").await;
    assert_eq!(third.status, 200, "{third:?}");
    assert_eq!(store.stops().await.len(), 3);
}

#[sqlx::test(migrations = false)]
async fn a_caller_whose_own_task_panics_is_told_the_stop_may_be_written(pool: PgPool) {
    let store = marked(&pool).await;
    // Logged by the caller's task as it joins the queue.
    let server = panicking(&store, "so its note was not kept").await;
    let held = store.lock("geekofio.steward_stopping").await;
    let token = Some(ROLE_HOLDER);
    let noted = request("POST", STOP, token, &[], br#"{"note":"drill"}"#);
    let first = open(server.address, &noted).await;
    until("writing", async || {
        store.waiting(&store.holder_login).await == 1
    })
    .await;
    let second = open(server.address, &noted).await;
    waiting(&server, 1).await;

    let third = answer(open(server.address, &noted).await).await.unwrap();

    assert_eq!(third.said(), (503, "unavailable"), "{third:?}");
    assert_eq!(third.body["detail"], UNSURE);
    held.rollback().await.unwrap();
    assert_eq!(answer(first).await.unwrap().status, 200);
    assert_eq!(answer(second).await.unwrap().status, 200);
    let after = send(server.address, "POST", STOP, token, b"").await;
    assert_eq!(after.status, 200, "{after:?}");
}

const GATE: i64 = 4_010_322;

/// Makes the gateway's second look at a check-in wait for [`GATE`]. The first is the lease's
/// own read, so what is changed while it waits falls between that read and the one of the
/// latest stop.
async fn gate_between_the_reads(store: &Store) {
    let sql = format!(
        "create sequence public.looks;
         create function public.gate() returns boolean language plpgsql volatile
             security definer as $$
         begin
             if nextval('public.looks') = 2 then
                 perform pg_advisory_xact_lock({GATE});
             end if;
             return true;
         end $$;
         alter table geekofio.steward_check_in enable row level security;
         create policy others on geekofio.steward_check_in
             to geekofio_steward using (true) with check (true);
         create policy gateway on geekofio.steward_check_in
             for select to geekofio_gateway using (public.gate())"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&store.owner)
        .await
        .unwrap();
}

/// A stop whose lease has been read and whose latest stop has not, and what holds it there.
async fn held_between_the_reads(
    store: &Store,
    server: &Running,
    before: impl AsyncFnOnce(),
) -> (TcpStream, sqlx::Transaction<'static, sqlx::Postgres>) {
    gate_between_the_reads(store).await;
    let mut gate = store.owner.begin().await.unwrap();
    sqlx::query("select pg_advisory_xact_lock($1)")
        .bind(GATE)
        .execute(&mut *gate)
        .await
        .unwrap();
    before().await;
    let bytes = request("POST", STOP, Some(ROLE_HOLDER), &[], b"");
    let stream = open(server.address, &bytes).await;
    until("between the reads", async || {
        store.waiting(&store.gateway_login).await == 1
    })
    .await;
    (stream, gate)
}

async fn resume_the_latest(store: &Store) {
    let made = stop::latest(&store.steward).await.unwrap().unwrap();
    stop::resume(&store.steward, made.id, made.recorded, "reviewed")
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_resume_between_the_two_reads_is_not_answered_as_stopped(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let (stream, gate) = held_between_the_reads(&store, &server, async || {}).await;
    resume_the_latest(&store).await;
    gate.rollback().await.unwrap();

    let answer = answer(stream).await.unwrap();
    assert_eq!(answer.said(), (503, "unavailable"), "{answer:?}");
    assert_eq!(answer.body["detail"], UNSEEN);
}

/// Makes the gateway's reads of the month's total sleep for as long as `public.held` has a
/// row.
async fn hold_readers(store: &Store) {
    store
        .run(
            "create table public.held ();
             insert into public.held default values;
             create function public.hold() returns boolean language plpgsql volatile
                 security definer as $$
             begin
                 while exists (select from public.held) loop
                     perform pg_sleep(0.02);
                 end loop;
                 return true;
             end $$;
             alter table geekofio.spending_total enable row level security;
             create policy gateway on geekofio.spending_total
                 for select to geekofio_gateway using (public.hold())",
        )
        .await;
}

async fn sleeping(store: &Store, login: &Login) -> i64 {
    sqlx::query_scalar(
        "select count(*) from pg_stat_activity where usename = $1 and wait_event = 'PgSleep'",
    )
    .bind(&login.name)
    .fetch_one(&store.owner)
    .await
    .unwrap()
}

// The lease's read finds the system stopped only by a stop that is not committed, which could
// be rolled back.
#[sqlx::test(migrations = false)]
async fn a_stop_still_in_flight_at_the_read_back_is_not_taken_for_made(pool: PgPool) {
    let store = marked(&pool).await;
    let mut server = store.people_server(Some(people())).await;
    server.limits.read_back = Duration::from_secs(20);
    let server = serve(server).await;
    gate_between_the_reads(&store).await;
    // Every connection of the gateway's pool is taken, so that the read-back waits for one.
    // The readers sleep rather than wait for a lock, which the server's sessions give up on
    // after five seconds. What follows has the ten seconds a caller waits for a connection.
    hold_readers(&store).await;
    let get = request("GET", "/v0/published", None, &[], b"");
    let mut readers = Vec::new();
    for _ in 0..8 {
        readers.push(open(server.address, &get).await);
    }
    until("the pool taken", async || {
        sleeping(&store, &store.gateway_login).await == 8
    })
    .await;
    let bytes = request("POST", STOP, Some(ROLE_HOLDER), &[], b"");
    let stream = open(server.address, &bytes).await;
    until("written", async || store.stops().await.len() == 1).await;
    resume_the_latest(&store).await;
    let mut other = store.owner.begin().await.unwrap();
    sqlx::query("insert into geekofio.steward_stop default values")
        .execute(&mut *other)
        .await
        .unwrap();
    let mut gate = store.owner.begin().await.unwrap();
    sqlx::query("select pg_advisory_xact_lock($1)")
        .bind(GATE)
        .execute(&mut *gate)
        .await
        .unwrap();
    store.run("delete from public.held").await;
    until("between the reads", async || {
        let held: bool = sqlx::query_scalar(
            "select exists (select from pg_stat_activity
              where usename = $1 and wait_event = 'advisory')",
        )
        .bind(&store.gateway_login.name)
        .fetch_one(&store.owner)
        .await
        .unwrap();
        held
    })
    .await;
    // Committed now, so that the read of the latest stop finds it.
    other.commit().await.unwrap();
    gate.rollback().await.unwrap();

    let answer = answer(stream).await.unwrap();
    assert_eq!(answer.said(), (503, "unavailable"), "{answer:?}");
    assert_eq!(answer.body["detail"], UNSEEN);
}

#[sqlx::test(migrations = false)]
async fn a_blank_note_does_not_take_the_place_of_a_later_one(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let held = store.lock("geekofio.steward_stopping").await;
    let token = Some(ROLE_HOLDER);
    let first = open(server.address, &request("POST", STOP, token, &[], b"")).await;
    until("writing", async || {
        store.waiting(&store.holder_login).await == 1
    })
    .await;
    let mut streams = vec![first];
    for (callers, body) in [(1, r#"{"note":"  \u00a0 "}"#), (2, r#"{"note":"real"}"#)] {
        let bytes = request("POST", STOP, token, &[], body.as_bytes());
        streams.push(open(server.address, &bytes).await);
        waiting(&server, callers).await;
    }
    held.rollback().await.unwrap();
    for stream in streams {
        assert_eq!(answer(stream).await.unwrap().status, 200);
    }
    assert_eq!(note(&store).await.as_deref(), Some("real"));
    assert_eq!(server.logged(), [""; 0]);
}

#[sqlx::test(migrations = false)]
async fn a_stop_record_that_stays_busy_is_said_to_be(pool: PgPool) {
    let store = marked(&pool).await;
    let server = running(&store).await;
    let held = store.lock("geekofio.steward_stopping").await;
    let bytes = request("POST", STOP, Some(ROLE_HOLDER), &[], b"");
    let stream = open(server.address, &bytes).await;
    // The store gives up on its lock after five seconds.
    until("given up once", async || !server.logged().is_empty()).await;
    assert_eq!(
        server.logged()[0],
        "a try at a stop failed: the stop record was busy"
    );
    held.rollback().await.unwrap();
    assert_eq!(answer(stream).await.unwrap().status, 200);
}

// The worst case for the holder's pool of three: every connection it can have goes silent,
// one try after another.
#[sqlx::test(migrations = false)]
async fn three_silent_connections_are_tried_past(pool: PgPool) {
    let store = marked(&pool).await;
    let proxy = Proxy::before(&store.holder_login).await;
    let (holder, gateway) = (proxy.url(&store.holder_login), &store.gateway_login.url);
    let mut server = start::people(&holder, gateway, None, Some(people()))
        .await
        .unwrap();
    // Long enough for a loaded machine to connect and write on the fourth try.
    server.limits.stop_attempt = Duration::from_secs(3);
    let server = serve(server).await;
    proxy.silence_at_begin(3);

    let begun = Instant::now();
    let token = Some(ROLE_HOLDER);
    let answer = send(server.address, "POST", STOP, token, b"").await;
    let taken = begun.elapsed();

    assert_eq!(answer.status, 200, "{:?}", server.logged());
    assert_eq!(server.logged().len(), 3, "{:?}", server.logged());
    assert!(
        taken >= Duration::from_secs(9) && taken < Duration::from_secs(20),
        "{taken:?}"
    );
    assert_eq!(store.stops().await.len(), 1);
}
