//! Every operation of the interface, on both base URLs, for each kind of caller.

mod common;

use common::*;
use geekofio_server::auth::Person;
use geekofio_server::route::{self, Base, OPERATIONS, Who};
use sqlx::PgPool;

/// A path with each parameter filled in.
fn filled(path: &str) -> String {
    let segments: Vec<&str> = path
        .split('/')
        .map(|segment| {
            if segment.starts_with('{') {
                "1"
            } else {
                segment
            }
        })
        .collect();
    segments.join("/")
}

/// What a refusal says beside its reason, or none for an answer that is not one.
fn detail(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "" => return None,
        "not_found" => "there is nothing at this address",
        "unauthenticated" => "no token, or one that is not known",
        "wrong_caller" => "this caller may not use the operation",
        "no_executor" => "the operation is not built",
        "stopped" => "the system is stopped",
        "review_required" => "the system is stopped until the stop is reviewed",
        other => panic!("no detail is expected for {other}"),
    })
}

#[test]
fn the_operations_are_the_interfaces() {
    let listed = interface::operations();
    assert_eq!(listed.len(), OPERATIONS.len());
    for operation in &listed {
        let built = OPERATIONS
            .iter()
            .find(|built| built.id == operation.id)
            .unwrap_or_else(|| panic!("{} is not handled", operation.id));
        assert_eq!(built.path, operation.path);
        assert_eq!(built.method, operation.method, "{}", operation.id);
    }
}

#[sqlx::test(migrations = false)]
async fn each_caller_of_each_operation_gets_the_answer_the_interface_gives(pool: PgPool) {
    let store = Store::new(&pool, true).await;
    store.check_in().await;
    let agents = serve(store.agents_server(Some(people())).await).await;
    let people_server = serve(store.people_server(Some(people())).await).await;
    let operations = interface::operations();
    let callers = [
        None,
        Some("unknown-token"),
        Some(ROLE_HOLDER),
        Some(LEASE_HOLDER),
    ];
    let mut stopped = false;
    // The stop goes last, so that the others are judged before and after it.
    let (stop, others): (Vec<_>, Vec<_>) = operations.iter().partition(|one| one.id == "stop");
    for operation in others.iter().chain(&stop).chain(&others) {
        for (base, server) in [(Base::Agents, &agents), (Base::People, &people_server)] {
            for token in callers {
                let path = filled(&operation.path);
                let served = match base {
                    Base::Agents => !path.starts_with("/v0/steward/"),
                    Base::People => !path.starts_with("/v0/calls"),
                };
                let known = token.filter(|token| *token != "unknown-token");
                let lease_holder = known == Some(LEASE_HOLDER);
                let expected = if !served {
                    (404, "not_found")
                } else if operation.takes_no_token() {
                    if operation.id == "readPublished" {
                        (200, "")
                    } else {
                        (501, "no_executor")
                    }
                } else if known.is_none() {
                    (401, "unauthenticated")
                } else if operation.is_an_agents() || !(lease_holder || operation.is_any_roles()) {
                    (403, "wrong_caller")
                } else if operation.id == "stop" {
                    stopped = true;
                    (200, "")
                } else if stopped && operation.id == "checkIn" {
                    (409, "review_required")
                } else if stopped && operation.id == "decide" {
                    (403, "stopped")
                } else {
                    (501, "no_executor")
                };
                let answer = send(server.address, &operation.method, &path, token, b"").await;
                assert_eq!(
                    answer.said(),
                    expected,
                    "{} on {base:?} with {token:?}",
                    operation.id
                );
                // The whole of a refusal, so that nothing of the request is in it.
                if let Some(detail) = detail(expected.1) {
                    let whole = serde_json::json!({
                        "outcome": "refused",
                        "reason": expected.1,
                        "detail": detail,
                    });
                    assert_eq!(answer.body, whole);
                }
            }
        }
    }
    assert!(stopped);
    assert_eq!(store.stops().await.len(), 2);
}

#[sqlx::test(migrations = false)]
async fn a_path_or_method_that_is_not_served_is_not_found_before_any_token(pool: PgPool) {
    let store = Store::new(&pool, true).await;
    let agents = serve(store.agents().await).await;
    let people_server = serve(store.people_server(Some(people())).await).await;
    for (method, path) in [
        ("GET", "/"),
        ("GET", "/v0"),
        ("GET", "/v0/published/"),
        ("GET", "/v0/publishedx"),
        ("POST", "/v0/published"),
        ("HEAD", "/v0/published"),
        ("GET", "/v0/steward/stop"),
        ("PUT", "/v0/steward/stop"),
        ("POST", "/v0/steward/stop/"),
        ("POST", "/v0/steward/stop/now"),
        ("GET", "/v0/steward/agents/"),
        ("GET", "/v0/steward/conformance"),
        ("GET", "/v0/calls/"),
        ("DELETE", "/v0/calls"),
    ] {
        for server in [&agents, &people_server] {
            for token in [None, Some(LEASE_HOLDER)] {
                let answer = send(server.address, method, path, token, b"").await;
                assert_eq!(answer.status, 404, "{method} {path}: {answer:?}");
            }
        }
    }
    // A query is no part of the path.
    let answer = send(agents.address, "GET", "/v0/published?x=1", None, b"").await;
    assert_eq!(answer.status, 200);
    assert_eq!(store.stops().await, [""; 0]);
    assert!(
        agents
            .logged()
            .iter()
            .all(|line| line == "- unknown 404 not_found")
    );
    assert!(route::find(Base::People, "POST", "/v0/steward/stop").is_some());
}

#[sqlx::test(migrations = false)]
async fn a_bearer_token_is_one_header_of_that_scheme(pool: PgPool) {
    let store = Store::new(&pool, true).await;
    let server = serve(store.people_server(Some(people())).await).await;
    let lease = "/v0/steward/lease";
    let bearer = format!("Authorization: Bearer {LEASE_HOLDER}");
    let cases: [(&[&str], u16); 6] = [
        (&[&format!("authorization: bEARER {LEASE_HOLDER}")], 501),
        (&[&format!("Authorization: Basic  {LEASE_HOLDER}")], 401),
        (&[&format!("Authorization: {LEASE_HOLDER}")], 401),
        (&["Authorization: Bearer "], 401),
        (&["Authorization: x"], 401),
        (&[&bearer, &bearer], 401),
    ];
    for (headers, status) in cases {
        let bytes = request("GET", lease, None, headers, b"");
        let answer = exchange(open(server.address, b"").await, &bytes).await;
        assert_eq!(answer.unwrap().status, status, "{headers:?}");
    }
    // Neither the digest nor part of the token passes.
    for token in [&hex(LEASE_HOLDER), &LEASE_HOLDER[1..]] {
        let answer = send(server.address, "GET", lease, Some(token), b"").await;
        assert_eq!(answer.status, 401);
    }
}

// No listener of the binary's knows both a person and an agent's operation, so the rule is
// asked directly.
#[test]
fn no_person_may_use_an_agents_operation() {
    for person in [Person::LeaseHolder, Person::RoleHolder] {
        assert!(!Who::Agent.allows(person));
        assert!(Who::AnyRole.allows(person));
    }
    assert!(!Who::LeaseHolder.allows(Person::RoleHolder));
}

// The agents' process tells a person from a stranger, and gives a person nothing.
#[sqlx::test(migrations = false)]
async fn a_persons_token_on_the_agents_side_is_the_wrong_caller(pool: PgPool) {
    let store = Store::new(&pool, true).await;
    let knowing = serve(store.agents_server(Some(people())).await).await;
    let not_told = serve(store.agents().await).await;
    for (method, path) in [("POST", "/v0/calls"), ("GET", "/v0/calls/1")] {
        for token in [LEASE_HOLDER, ROLE_HOLDER] {
            let answer = send(knowing.address, method, path, Some(token), b"").await;
            assert_eq!(answer.said(), (403, "wrong_caller"));
            let answer = send(not_told.address, method, path, Some(token), b"").await;
            assert_eq!(answer.said(), (401, "unauthenticated"));
        }
        let answer = send(knowing.address, method, path, Some("unknown"), b"").await;
        assert_eq!(answer.said(), (401, "unauthenticated"));
    }
    let logged = knowing.logged().join("\n");
    assert!(logged.contains("POST call 403 wrong_caller"), "{logged}");
    for secret in [LEASE_HOLDER, &hex(LEASE_HOLDER), "Holder", "holder"] {
        assert!(!logged.contains(secret), "{logged}");
    }
}
