//! The build script's rule for the test-only constructor.

#[path = "../guard.rs"]
mod guard;

use guard::hooks_allowed;

#[test]
fn only_an_unoptimised_development_build_may_carry_the_hooks() {
    assert!(hooks_allowed("debug", "0"));
    for (profile, opt_level) in [
        ("release", "0"),
        ("release", "3"),
        ("debug", "1"),
        ("debug", "s"),
        ("", ""),
    ] {
        assert!(!hooks_allowed(profile, opt_level), "{profile} {opt_level}");
    }
}
