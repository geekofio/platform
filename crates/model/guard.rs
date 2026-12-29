/// Whether the test-only constructor may be built: only into an unoptimised build of a profile
/// that descends from `dev`. `debug_assertions` is not asked, since any profile can turn it on.
pub fn hooks_allowed(profile: &str, opt_level: &str) -> bool {
    profile == "debug" && opt_level == "0"
}
