//! `conformance/status.json` is published as fact, so it has to keep its format and name tests
//! that exist.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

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

/// Whether `source` holds a function `name` that `cargo test` runs.
fn runs(source: &str, name: &str) -> bool {
    let (mut test, mut ignored) = (false, false);
    for line in source.lines().map(str::trim) {
        if line == "#[test]"
            || line.starts_with("#[tokio::test")
            || line.starts_with("#[sqlx::test")
        {
            test = true;
        } else if line.starts_with("#[ignore") {
            ignored = true;
        } else if !line.starts_with("#[") && !line.starts_with("//") {
            let rest = line.strip_prefix("async ").unwrap_or(line);
            let found = rest
                .strip_prefix("fn ")
                .and_then(|rest| rest.split_once('('));
            if test && !ignored && found.is_some_and(|(found, _)| found == name) {
                return true;
            }
            (test, ignored) = (false, false);
        }
    }
    false
}

fn evidence(value: &Value) -> Checked {
    let cited = text(value)?;
    let found = cited.split_once("::").is_some_and(|(path, name)| {
        fs::read_to_string(root().join(path)).is_ok_and(|source| runs(&source, name))
    });
    require(found, || format!("no such test: {cited}"))
}

fn safeguard(value: &Value, id: &str) -> Checked {
    fields(value, &["id", "status", "does", "cases", "missing"])?;
    require(value["id"] == id, || {
        format!("expected {id}: {}", value["id"])
    })?;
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
    let source = "#[sqlx::test(migrations = false)]\nasync fn real(pool: PgPool) {}\n\
                  #[test]\n#[ignore]\nfn skipped() {}\n\
                  // #[test]\nfn commented() {}\n";
    assert!(runs(source, "real"));
    for name in ["rea", "skipped", "commented"] {
        assert!(!runs(source, name), "{name}");
    }
}
