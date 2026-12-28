//! The fetcher as it ships, built without `insecure-test-hooks` when tested on its own.

#[path = "../../tests/common/ranges.rs"]
mod ranges;

use geekofio_fetch::{AddressPolicy, Config, FetchError, Fetcher, Range, TEST_HOOKS};
use ranges::{PUBLIC, REFUSED, ip};

#[test]
fn the_build_under_test_has_the_expected_feature_set() {
    // CI sets this where this package is tested alone.
    if std::env::var_os("REQUIRE_NO_TEST_HOOKS").is_some() {
        assert!(!std::hint::black_box(TEST_HOOKS));
    }
}

#[test]
fn the_default_policy_refuses_every_range() {
    let policy = AddressPolicy::public();
    for &(address, range) in REFUSED {
        assert_eq!(policy.check(ip(address)), Err(range), "{address}");
    }
    for &address in PUBLIC {
        assert_eq!(policy.check(ip(address)), Ok(()), "{address}");
    }
}

#[tokio::test]
async fn a_name_for_this_machine_is_refused() {
    let fetcher = Fetcher::new(Config::new(["localhost"])).unwrap();
    let error = fetcher.get("https://localhost/").await.unwrap_err();
    assert!(
        matches!(
            error,
            FetchError::AddressRefused {
                range: Range::Loopback,
                ..
            }
        ),
        "{error:?}"
    );
}
