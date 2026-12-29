mod guard;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=guard.rs");
    let set = |name: &str| std::env::var(name).unwrap_or_default();
    let hooks = std::env::var_os("CARGO_FEATURE_INSECURE_TEST_HOOKS").is_some();
    assert!(
        !hooks || guard::hooks_allowed(&set("PROFILE"), &set("OPT_LEVEL")),
        "insecure-test-hooks must not be built into a release"
    );
}
