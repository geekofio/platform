//! Whoever holds a role stops the system, and nothing in the request's body refuses it.

mod common;

use std::time::{Duration, SystemTime};

use common::proxy::Proxy;
use common::*;
use geekofio_server::{Server, start};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, Pending};
use geekofio_store::lease::{self, LeaseState};
use geekofio_store::{stop, text};
use sqlx::PgPool;
use tokio::io::AsyncWriteExt;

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
    let bytes = request("POST", STOP, Some(LEASE_HOLDER), &[], b"");
    streams.push(open(server.address, &bytes).await);
    until("two waiting", async || {
        store.waiting(&store.holder_login).await == 2
    })
    .await;
    // Time for the others to have joined them, were there nothing to keep them apart.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(store.waiting(&store.holder_login).await, 2);
    held.rollback().await.unwrap();
    for stream in streams {
        let answer = answer(stream).await.unwrap();
        assert_eq!(answer.status, 200, "{answer:?}");
        assert_eq!(answer.body["state"], "stopped");
    }
    // The one that was being written, the one the twenty shared, and the other person's.
    assert_eq!(store.stops().await.len(), 3);
    assert_stopped(&store).await;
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
    for body in [&b""[..], br#"{"note":"second"}"#, br#"{"note":"third"}"#] {
        let bytes = request("POST", STOP, token, &[], body);
        streams.push(open(server.address, &bytes).await);
        // So that they join in this order.
        tokio::time::sleep(Duration::from_millis(200)).await;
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
