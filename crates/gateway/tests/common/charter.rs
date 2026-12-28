use std::path::Path;

use geekofio_gateway::Engine;

pub fn charter_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../charter/policies")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "cannot read {}: {error}. Run `git submodule update --init`.",
            path.display()
        )
    })
}

pub fn charter_engine() -> Engine {
    Engine::new(
        &charter_file("schema.cedarschema"),
        &charter_file("permitted.cedar"),
        &charter_file("autonomous.cedar"),
    )
    .unwrap()
}
