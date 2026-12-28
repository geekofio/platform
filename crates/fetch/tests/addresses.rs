//! The address policy on the address that is dialled, and the certificate behind it.

mod common;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use common::ranges::{PUBLIC, REFUSED, ip};
use common::{Chain, HOSTS, Server, client, config, hooked, ok, resolving, unrouted};
use geekofio_fetch::{AddressPolicy, FetchError, Range};

const PUBLIC_V4: &str = "93.184.215.14";

#[tokio::test]
async fn every_refused_range_is_refused_before_dialling() {
    let server = Server::start(|_| ok("page")).await;
    for &(address, range) in REFUSED {
        let client = resolving(&server, config(), AddressPolicy::public(), move |_, _| {
            vec![ip(address)]
        });
        assert_eq!(
            client.get("https://a.test/").await,
            Err(FetchError::AddressRefused {
                host: "a.test".into(),
                address: ip(address),
                range,
            }),
            "{address}"
        );
        assert!(client.network.dials.lock().unwrap().is_empty(), "{address}");
    }
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn public_addresses_are_dialled_as_checked() {
    let server = Server::start(|_| ok("page")).await;
    for &address in PUBLIC {
        let client = resolving(&server, config(), AddressPolicy::public(), move |_, _| {
            vec![ip(address)]
        });
        assert!(client.get("https://a.test/").await.is_ok(), "{address}");
        let dials = client.network.dials.lock().unwrap().clone();
        // One for robots.txt and one for the page.
        assert_eq!(dials, [SocketAddr::new(ip(address), 443); 2], "{address}");
    }
}

#[tokio::test]
async fn one_refused_candidate_refuses_the_name() {
    let server = Server::start(|_| ok("page")).await;
    for answers in [[PUBLIC_V4, "10.0.0.1"], ["10.0.0.1", PUBLIC_V4]] {
        let client = resolving(&server, config(), AddressPolicy::public(), move |_, _| {
            answers.map(ip).to_vec()
        });
        let error = client.get("https://a.test/").await.unwrap_err();
        assert!(matches!(
            error,
            FetchError::AddressRefused {
                range: Range::Private,
                ..
            }
        ));
        assert!(client.network.dials.lock().unwrap().is_empty());
    }
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn the_test_policy_admits_loopback_and_nothing_else() {
    let server = Server::start(|_| ok("page")).await;
    let policy = AddressPolicy::public_and_loopback_for_tests();
    for &(address, range) in REFUSED {
        let expected = if range == Range::Loopback {
            Ok(())
        } else {
            Err(range)
        };
        assert_eq!(policy.check(ip(address)), expected, "{address}");
    }
    assert!(
        client(&server, config())
            .get("https://a.test/")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a_second_dns_answer_cannot_move_the_connection() {
    let public = Server::start(|_| ok("public")).await;
    let secret = Server::start(|_| ok("secret")).await;
    let (public_port, secret_port) = (public.port, secret.port);
    let client = hooked(
        config(),
        AddressPolicy::public(),
        vec![public.root.clone(), secret.root.clone()],
        |_, before| {
            let first = before == 0;
            vec![ip(if first { PUBLIC_V4 } else { "127.0.0.1" })]
        },
        move |checked| {
            let port = if checked.ip() == ip(PUBLIC_V4) {
                public_port
            } else {
                secret_port
            };
            SocketAddr::from((Ipv4Addr::LOCALHOST, port))
        },
    );

    // robots.txt itself is one lookup and one connection.
    let error = client.get("https://a.test/robots.txt").await.unwrap();
    assert_eq!(error.status, 404);
    assert_eq!(client.network.lookups.lock().unwrap().len(), 1);
    let dials = client.network.dials.lock().unwrap().clone();
    assert_eq!(dials, [SocketAddr::new(ip(PUBLIC_V4), 443)]);
    assert_eq!(public.seen().len(), 1);

    let error = client.get("https://a.test/next").await.unwrap_err();
    assert!(matches!(
        error,
        FetchError::AddressRefused {
            range: Range::Loopback,
            ..
        }
    ));
    assert!(secret.seen().is_empty());
}

/// One server on `127.0.0.1` and one on `::1`. The OS picks the port for the first only, so
/// another pair is tried when it is taken on the second.
async fn servers_sharing_a_port() -> (Server, Server) {
    for _ in 0..10 {
        let v4 = Server::start(|_| ok("other")).await;
        let address = SocketAddr::from((Ipv6Addr::LOCALHOST, v4.port));
        if let Ok(v6) = Server::listening(address, &HOSTS, |_| ok("checked")).await {
            return (v4, v6);
        }
    }
    panic!("no port was free on both loopback addresses");
}

#[tokio::test]
async fn without_rerouting_the_checked_address_is_dialled() {
    let server = Server::start(|_| ok("page")).await;
    let loopback = unrouted(&server, vec![server.root.clone()], |_, _| {
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]
    });
    assert_eq!(loopback.get("https://a.test/").await.unwrap().body, b"page");

    // Two servers on one port. The first answer names one of them and later answers the other.
    let (other, checked) = servers_sharing_a_port().await;
    let roots = vec![checked.root.clone(), other.root.clone()];
    let rebinding = unrouted(&other, roots, |_, before| {
        let first = before == 0;
        vec![ip(if first { "::1" } else { "127.0.0.1" })]
    });
    let page = rebinding.get("https://a.test/robots.txt").await.unwrap();
    assert_eq!(page.body, b"checked");
    assert_eq!(rebinding.network.lookups.lock().unwrap().len(), 1);
    assert!(other.seen().is_empty());
}

#[tokio::test]
async fn the_next_checked_address_is_tried() {
    let server = Server::start(|_| ok("page")).await;
    let port = server.port;
    let dead: IpAddr = ip("93.184.215.1");
    let client = hooked(
        config(),
        AddressPolicy::public(),
        vec![server.root.clone()],
        move |_, _| vec![dead, ip(PUBLIC_V4)],
        move |checked| {
            let port = if checked.ip() == dead { 1 } else { port };
            SocketAddr::from((Ipv4Addr::LOCALHOST, port))
        },
    );
    assert!(client.get("https://a.test/").await.is_ok());

    // The first address that connects is used, and no other is dialled.
    let both = resolving(&server, config(), AddressPolicy::public(), |_, _| {
        vec![ip(PUBLIC_V4), ip("93.184.215.1")]
    });
    assert!(both.get("https://a.test/robots.txt").await.is_ok());
    let dialled = [SocketAddr::new(ip(PUBLIC_V4), 443)];
    assert_eq!(*both.network.dials.lock().unwrap(), dialled);
}

#[tokio::test]
async fn names_are_looked_up_rooted() {
    let server = Server::start(|_| ok("page")).await;
    let client = client(&server, config());
    // The certificate names `a.test`, so verification does not see the dot.
    assert!(client.get("https://a.test/").await.is_ok());
    assert_eq!(
        *client.network.lookups.lock().unwrap(),
        ["a.test.", "a.test."]
    );
    assert!(server.seen().iter().all(|seen| seen.host == "a.test"));
}

#[tokio::test]
async fn resolution_and_connection_failures_are_named() {
    let server = Server::start(|_| ok("page")).await;
    let nothing = resolving(&server, config(), AddressPolicy::public(), |_, _| vec![]);
    assert_eq!(
        nothing.get("https://a.test/").await,
        Err(FetchError::Resolve("a.test".into()))
    );
    let closed = hooked(
        config(),
        AddressPolicy::public(),
        vec![server.root.clone()],
        |_, _| vec![ip(PUBLIC_V4)],
        |_| SocketAddr::from((Ipv4Addr::LOCALHOST, 1)),
    );
    assert_eq!(
        closed.get("https://a.test/").await,
        Err(FetchError::Connect("a.test".into()))
    );
}

#[tokio::test]
async fn certificates_are_verified_against_the_host_name() {
    let tls_failed = Err(FetchError::Tls("a.test".into()));
    let server = Server::start(|_| ok("page")).await;
    let other = Server::start(|_| ok("page")).await;
    let port = server.port;
    let untrusted = hooked(
        config(),
        AddressPolicy::public(),
        vec![other.root.clone()],
        |_, _| vec![ip(PUBLIC_V4)],
        move |_| SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
    );
    assert_eq!(untrusted.get("https://a.test/").await, tls_failed);

    let misnamed = Server::with_names(&["b.test"], |_| ok("page")).await;
    let client = client(&misnamed, config());
    assert_eq!(client.get("https://a.test/").await, tls_failed);
    assert!(misnamed.seen().is_empty());
    assert!(client.get("https://b.test/robots.txt").await.is_ok());
}

#[tokio::test]
async fn what_the_bundle_trusts() {
    let tls_failed = Err(FetchError::Tls("a.test".into()));
    let other = Server::start(|_| ok("page")).await;
    for (chain, accepted) in [
        (Chain::Expired, false),
        (Chain::ExpiredAuthority, true),
        (Chain::SelfSigned, true),
        (Chain::LeafAsAuthority, true),
    ] {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let server = Server::presenting(chain, address, &HOSTS, |_| ok("page"))
            .await
            .unwrap();
        let port = server.port;
        for (root, expected) in [(&server.root, accepted), (&other.root, false)] {
            let client = hooked(
                config(),
                AddressPolicy::public(),
                vec![root.clone()],
                |_, _| vec![ip(PUBLIC_V4)],
                move |_| SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            );
            let result = client.get("https://a.test/robots.txt").await;
            if expected {
                assert!(result.is_ok(), "{}: {result:?}", chain as u8);
            } else {
                assert_eq!(result, tls_failed, "{}", chain as u8);
            }
        }
    }
}

#[tokio::test]
async fn a_stalled_handshake_meets_the_connect_timeout() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = Server::start(|_| ok("page")).await;
    let mut config = config();
    config.connect_timeout = Duration::from_millis(300);
    let client = hooked(
        config,
        AddressPolicy::public(),
        vec![server.root.clone()],
        |_, _| vec![ip(PUBLIC_V4)],
        move |_| SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
    );
    let started = Instant::now();
    assert_eq!(
        client.get("https://a.test/").await,
        Err(FetchError::Timeout)
    );
    assert!(started.elapsed() < Duration::from_secs(10));
}
