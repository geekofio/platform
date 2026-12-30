//! `conformance/status.json` is published as fact, so it has to keep its format and name tests
//! that exist.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use syn::{Attribute, Ident, Item};

const SAFEGUARDS: [&str; 6] = [
    "lease-and-stop",
    "forbidden-actions",
    "human-decisions",
    "record",
    "limits",
    "one-step",
];

type Checked = Result<(), String>;

fn root() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

fn published() -> Value {
    let source = fs::read_to_string(root().join("conformance/status.json")).unwrap();
    serde_json::from_str(&source).unwrap()
}

fn require(holds: bool, why: impl FnOnce() -> String) -> Checked {
    if holds { Ok(()) } else { Err(why()) }
}

fn fields(value: &Value, names: &[&str]) -> Checked {
    let object = value.as_object();
    let exact = object.is_some_and(|object| {
        object.len() == names.len() && names.iter().all(|name| object.contains_key(*name))
    });
    require(exact, || format!("expected exactly {names:?} in {value}"))
}

fn list(value: &Value) -> Result<&Vec<Value>, String> {
    value
        .as_array()
        .ok_or_else(|| format!("not a list: {value}"))
}

fn text(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| format!("not a sentence: {value}"))
}

/// A `.rs` file under `crates/`, named from the repository root with no `.` or `..`.
fn inside_crates(path: &str) -> bool {
    path.starts_with("crates/")
        && path.ends_with(".rs")
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Whether these attributes can keep what carries them out of a test run. `cfg(test)` cannot.
fn conditional(attributes: &[Attribute]) -> bool {
    attributes.iter().any(|attribute| {
        let path = attribute.path();
        path.is_ident("cfg_attr")
            || path.is_ident("cfg")
                && !attribute
                    .parse_args::<Ident>()
                    .is_ok_and(|only| only == "test")
    })
}

fn is_test(attribute: &Attribute) -> bool {
    let segments = attribute.path().segments.iter();
    let path: Vec<String> = segments.map(|segment| segment.ident.to_string()).collect();
    matches!(
        path.join("::").as_str(),
        "test" | "tokio::test" | "sqlx::test"
    )
}

fn among(items: &[Item], name: &str) -> bool {
    items.iter().any(|item| match item {
        Item::Fn(function) => {
            let attributes = &function.attrs;
            function.sig.ident == name
                && attributes.iter().any(is_test)
                && !attributes.iter().any(|one| one.path().is_ident("ignore"))
                && !conditional(attributes)
        }
        Item::Mod(module) => {
            !conditional(&module.attrs)
                && module
                    .content
                    .as_ref()
                    .is_some_and(|(_, items)| among(items, name))
        }
        _ => false,
    })
}

/// Whether `source` holds a function `name` that `cargo test` runs. A file that does not
/// parse holds none.
fn runs(source: &str, name: &str) -> bool {
    syn::parse_file(source).is_ok_and(|file| !conditional(&file.attrs) && among(&file.items, name))
}

fn evidence(value: &Value) -> Checked {
    let cited = text(value)?;
    let found = cited.split_once("::").is_some_and(|(path, name)| {
        inside_crates(path)
            && fs::read_to_string(root().join(path)).is_ok_and(|source| runs(&source, name))
    });
    require(found, || format!("no such test: {cited}"))
}

fn safeguard(value: &Value, id: &str) -> Checked {
    fields(
        value,
        &["id", "summary", "status", "does", "cases", "missing"],
    )?;
    require(value["id"] == id, || {
        format!("expected {id}: {}", value["id"])
    })?;
    text(&value["summary"])?;
    for sentence in list(&value["does"])?.iter().chain(list(&value["missing"])?) {
        text(sentence)?;
    }
    let cases = list(&value["cases"])?;
    for case in cases {
        fields(case, &["says", "test"])?;
        text(&case["says"])?;
        evidence(&case["test"])?;
    }
    let missing = !list(&value["missing"])?.is_empty();
    let fits = match text(&value["status"])? {
        "enforced" => !cases.is_empty() && !missing,
        "partly" => !cases.is_empty() && missing,
        "not-yet" => cases.is_empty(),
        _ => false,
    };
    require(fits, || format!("{id}: the status does not fit"))
}

fn check(status: &Value) -> Checked {
    fields(status, &["safeguards", "floors", "gaps", "example"])?;

    let safeguards = list(&status["safeguards"])?;
    require(safeguards.len() == SAFEGUARDS.len(), || {
        "there are six safeguards".to_owned()
    })?;
    for (value, id) in safeguards.iter().zip(SAFEGUARDS) {
        safeguard(value, id)?;
    }

    let mut numbers = Vec::new();
    for floor in list(&status["floors"])? {
        fields(floor, &["number", "status", "note"])?;
        numbers.push(floor["number"].as_u64());
        let status = text(&floor["status"])?;
        require(["software", "human", "neither"].contains(&status), || {
            format!("not a floor's status: {status}")
        })?;
        text(&floor["note"])?;
    }
    numbers.sort_unstable();
    require(numbers.into_iter().eq((1..=10).map(Some)), || {
        "floors are 1 to 10, once each".to_owned()
    })?;

    for gap in list(&status["gaps"])? {
        text(gap)?;
    }

    let example = &status["example"];
    fields(example, &["title", "steps"])?;
    text(&example["title"])?;
    for step in list(&example["steps"])? {
        fields(step, &["says", "safeguard", "test"])?;
        text(&step["says"])?;
        let id = text(&step["safeguard"])?;
        require(SAFEGUARDS.contains(&id), || {
            format!("not a safeguard: {id}")
        })?;
        if !step["test"].is_null() {
            evidence(&step["test"])?;
        }
    }
    Ok(())
}

#[test]
fn the_published_status_holds_to_its_format_and_evidence() {
    check(&published()).unwrap();
}

#[test]
fn a_status_that_claims_more_than_it_shows_is_refused() {
    let this = "crates/gateway/tests/status.rs";
    let breaks = [
        ("/safeguards/0/status", json!("enforced")),
        ("/safeguards/0/status", json!("not-yet")),
        ("/safeguards/0/cases", json!([])),
        ("/safeguards/0/missing", json!([])),
        ("/safeguards/0/id", json!("record")),
        ("/safeguards/0/summary", json!(" ")),
        (
            "/safeguards/0/cases/0/test",
            json!(format!("{this}::no_such_test")),
        ),
        // A function that is there and is not a test.
        (
            "/safeguards/0/cases/0/test",
            json!(format!("{this}::published")),
        ),
        (
            "/example/steps/0/test",
            json!("crates/none.rs::the_published_status"),
        ),
        ("/floors/0/number", json!(2)),
        ("/floors/0/status", json!("mostly")),
    ];
    for (at, to) in breaks {
        let mut status = published();
        *status.pointer_mut(at).unwrap() = to.clone();
        assert!(check(&status).is_err(), "{at} = {to}");
    }
}

#[test]
fn only_a_test_that_runs_is_evidence() {
    for source in [
        "#[test]\nfn cited() {}",
        "#[sqlx::test(migrations = false)]\nasync fn cited(pool: PgPool) {}",
        "#[tokio::test]\n/// Said.\nasync fn cited() {}",
        "#![cfg(test)]\n#[cfg(test)]\nmod tests { #[test]\n fn cited() {} }",
    ] {
        assert!(runs(source, "cited"), "{source}");
    }
    for source in [
        "#[test]\nfn cite() {}",
        "fn cited() {}",
        "#[test]\n#[ignore]\nfn cited() {}",
        "// #[test]\nfn cited() {}",
        "/*\n#[test]\nfn cited() {}\n*/",
        "const TEXT: &str = r#\"\n#[test]\nfn cited() {}\n\"#;",
        "#[cfg(any())]\n#[test]\nfn cited() {}",
        "#[test]\n#[cfg(feature = \"off\")]\nfn cited() {}",
        "#[cfg_attr(unix, ignore)]\n#[test]\nfn cited() {}",
        "#[cfg(not(test))]\nmod tests { #[test]\n fn cited() {} }",
        "#![cfg(unix)]\n#[test]\nfn cited() {}",
        "fn outer() { #[test]\n fn cited() {} }",
        "#[test]\nfn cited() {}\nfn broken( {}",
    ] {
        assert!(!runs(source, "cited"), "{source}");
    }
}

#[test]
fn evidence_is_a_rust_file_under_crates() {
    assert!(inside_crates("crates/gateway/tests/status.rs"));
    for path in [
        "/crates/gateway/tests/status.rs",
        "crates/../crates/gateway/tests/status.rs",
        "crates/./gateway/tests/status.rs",
        "crates//gateway/tests/status.rs",
        "conformance/status.rs",
        "crates/gateway/Cargo.toml",
    ] {
        assert!(!inside_crates(path), "{path}");
    }
    let this = "crates/gateway/tests/status.rs::evidence_is_a_rust_file_under_crates";
    evidence(&json!(this)).unwrap();
    for cited in [
        format!("{}/{this}", root().display()),
        format!("crates/../{this}"),
    ] {
        assert!(evidence(&json!(cited)).is_err(), "{cited}");
    }
}
