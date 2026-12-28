//! Every write in the store goes through `durable`, as far as its source text can show.
//!
//! Outside `durable.rs`, nothing opens a transaction or takes a connection, and a statement
//! runs either on a variable named `transaction` or, if it reads, on the pool. This reads text,
//! not types: it cannot see a write made by a function that a `select` calls, a statement built
//! at run time, a `transaction` variable from elsewhere, or anything in `migration.rs`.

use std::fs;
use std::path::Path;

/// The one module that opens transactions, and the migrator, which pins its own connection.
const EXEMPT: [&str; 2] = ["durable.rs", "migration.rs"];

const OPENERS: [&str; 6] = [
    ".begin(",
    "begin_with",
    ".acquire(",
    "try_acquire",
    ".detach(",
    "raw_sql",
];

const IN_TRANSACTION: &str = "&mut *transaction";

const WRITES: [&str; 8] = [
    "insert", "update", "delete", "merge", "truncate", "call", "nextval", "copy",
];

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
}

/// The text of `const name`, up to its closing semicolon.
fn constant<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    let start = source.find(&format!("const {name}: "))?;
    let rest = &source[start..];
    let end = [rest.find("\";"), rest.find(");")];
    Some(&rest[..end.into_iter().flatten().min()?])
}

/// Whether the statement built by `call`, the text from `sqlx::query` on, only reads.
fn reads(source: &str, call: &str) -> bool {
    let named = words(call)
        .filter(|word| word.len() > 1 && word.chars().all(|c| c.is_ascii_uppercase() || c == '_'));
    let mut text = call.to_owned();
    for name in named {
        match constant(source, name) {
            Some(definition) => text.push_str(definition),
            None => return false,
        }
    }
    !words(&text).any(|word| WRITES.contains(&word.to_ascii_lowercase().as_str()))
}

fn violations(source: &str) -> Vec<String> {
    let source: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .map(|line| format!("{line}\n"))
        .collect();
    let mut found: Vec<String> = OPENERS
        .iter()
        .filter(|opener| source.contains(*opener))
        .map(|opener| (*opener).to_owned())
        .collect();

    for (at, _) in source.match_indices('.') {
        let rest = &source[at + 1..];
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || *c == '_')
            .collect();
        let runs = name.starts_with("execute") || name.starts_with("fetch");
        let Some(arguments) = rest[name.len()..].strip_prefix('(').filter(|_| runs) else {
            continue;
        };
        let executor = arguments.split(')').next().unwrap_or_default().trim();
        if executor == IN_TRANSACTION {
            continue;
        }
        let statement = source[..at]
            .rfind("sqlx::query")
            .map(|start| &source[start..at]);
        // A semicolon between them means the query was built somewhere else.
        let read = name.starts_with("fetch")
            && statement.is_some_and(|call| !call.contains(';') && reads(&source, call));
        if !read {
            found.push(format!(".{name}({executor})"));
        }
    }
    found
}

fn check(directory: &Path, checked: &mut Vec<String>, found: &mut Vec<String>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check(&path, checked, found);
            continue;
        }
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if EXEMPT.contains(&name.as_str()) {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap();
        found.extend(violations(&source).iter().map(|v| format!("{name}: {v}")));
        checked.push(name);
    }
}

#[test]
fn every_write_goes_through_durable() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let (mut checked, mut found) = (Vec::new(), Vec::new());

    check(&source, &mut checked, &mut found);

    assert_eq!(found, [""; 0]);
    for name in [
        "agents.rs",
        "approval.rs",
        "audit.rs",
        "lease.rs",
        "ledger.rs",
    ] {
        assert!(checked.iter().any(|one| one == name), "{name} was not read");
    }
}

#[test]
fn a_write_outside_durable_is_found() {
    const HEADER: &str = "const ADD: &str = \"insert into t values (1)\";
        const READ: &str = \"select 1\";\n";
    for body in [
        "let mut t = pool.begin().await?;",
        "let mut t = pool.begin_with(\"begin\").await?;",
        "let mut c = pool.acquire().await?;",
        "sqlx::raw_sql(READ)",
        "sqlx::query(ADD).execute(pool).await?;",
        "sqlx::query(READ).execute(pool).await?;",
        "sqlx::query(ADD).bind(1).execute(&self.pool).await?;",
        "sqlx::query_scalar(ADD).fetch_one(pool).await?;",
        "sqlx::query(\"delete from t\").fetch_all(pool).await?;",
        "sqlx::query(ELSEWHERE).fetch_all(pool).await?;",
        "let q = sqlx::query(READ); q.fetch_all(pool).await?;",
        "insert.execute(pool).await?;",
        "pool.execute(ADD).await?;",
    ] {
        let source = format!("{HEADER}{body}");
        assert_ne!(violations(&source), [""; 0], "{body}");
    }
    for body in [
        "sqlx::query(ADD).execute(&mut *transaction).await?;",
        "sqlx::query_scalar(ADD).fetch_one(&mut *transaction).await?;",
        "sqlx::query_scalar(READ).fetch_one(pool).await?;",
        "sqlx::query_as::<_, (i64,)>(READ).fetch_optional(pool).await?;",
        "// pool.begin() in a comment",
    ] {
        let source = format!("{HEADER}{body}");
        assert_eq!(violations(&source), [""; 0], "{body}");
    }
}
