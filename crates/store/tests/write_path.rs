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

const OPENERS: [&str; 9] = [
    ".begin(",
    "::begin(",
    "begin_with",
    "try_begin",
    ".acquire(",
    "::acquire(",
    "try_acquire",
    ".detach(",
    "raw_sql",
];

const IN_TRANSACTION: &str = "&mut *transaction";

const WRITES: [&str; 14] = [
    "insert", "update", "delete", "merge", "truncate", "call", "nextval", "setval", "copy",
    "create", "drop", "alter", "grant", "revoke",
];

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
}

/// The bytes of the string literal that `text` starts with, quotes included.
fn literal(text: &str) -> Option<usize> {
    let mut escaped = false;
    for (at, c) in text.strip_prefix('"')?.char_indices() {
        if c == '"' && !escaped {
            return Some(at + 2);
        }
        escaped = c == '\\' && !escaped;
    }
    None
}

/// The bytes of the bracketed text that `text` starts with, brackets included. A bracket in a
/// string literal is not counted.
fn bracketed(text: &str, open: char, close: char) -> Option<usize> {
    if !text.starts_with(open) {
        return None;
    }
    let (mut depth, mut at) = (0_usize, 0);
    while let Some(c) = text[at..].chars().next() {
        if c == '"' {
            at += literal(&text[at..])?;
            continue;
        }
        at += c.len_utf8();
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(at);
            }
        }
    }
    None
}

/// The value of `const name`, if it is a string literal or a `concat!`.
fn constant<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    let start = source.find(&format!("const {name}: "))?;
    let value = source[start..].split_once('=')?.1.trim_start();
    let length = match value.strip_prefix("concat!") {
        Some(arguments) => "concat!".len() + bracketed(arguments, '(', ')')?,
        None => literal(value)?,
    };
    Some(&value[..length])
}

/// Whether `text` is nothing but method calls, so that the query before it is the one run.
fn only_methods(text: &str) -> bool {
    let mut rest = text.trim_start();
    while let Some(method) = rest.strip_prefix('.') {
        let after = method.trim_start_matches(|c: char| c.is_alphanumeric() || c == '_');
        let Some(length) = bracketed(after, '(', ')') else {
            return false;
        };
        rest = after[length..].trim_start();
    }
    rest.is_empty()
}

/// Whether the statement run by `call`, the text from `sqlx::query` to the fetch, only reads.
/// It has to be written there or in a constant, so that it can be read.
fn reads(source: &str, call: &str) -> bool {
    let rest = call
        .trim_start_matches("sqlx::query")
        .trim_start_matches(|c: char| c.is_ascii_lowercase() || c == '_');
    let rest = match rest.strip_prefix("::") {
        Some(generics) => match bracketed(generics, '<', '>') {
            Some(length) => &generics[length..],
            None => return false,
        },
        None => rest,
    };
    let Some(length) = bracketed(rest, '(', ')') else {
        return false;
    };
    let argument = rest[1..length - 1].trim().trim_end_matches(',').trim_end();
    let statement = if literal(argument) == Some(argument.len()) {
        Some(argument)
    } else {
        let named = argument
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        constant(source, argument).filter(|_| named)
    };
    only_methods(&rest[length..])
        && statement.is_some_and(|sql| {
            !words(sql).any(|word| WRITES.contains(&word.to_ascii_lowercase().as_str()))
        })
}

fn violations(source: &str) -> Vec<String> {
    let source: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .map(|line| format!("{line}\n"))
        .collect::<String>()
        .replace("durable::begin(", "durable::opened(");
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
        let read = name.starts_with("fetch") && statement.is_some_and(|call| reads(&source, call));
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
        const INSERT2: &str = concat!(\"insert into \", \"t values (2)\");
        const READ: &str = \"select 1\";
        const READ2: &str = concat!(\"select \", \"(2)\");
        const ALIAS: &str = READ;\n";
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
        "sqlx::query(INSERT2).fetch_all(pool).await?;",
        "sqlx::query(ALIAS).fetch_all(pool).await?;",
        "async fn f(sql: &'static str) { sqlx::query(sql).fetch_all(pool).await?; }",
        "let sql = READ; sqlx::query(sql).fetch_all(pool).await?;",
        "sqlx::query(self.statement).fetch_all(pool).await?;",
        "sqlx::query(AssertSqlSafe(text)).fetch_all(pool).await?;",
        "sqlx::query(READ) } fn f(q: Query) { q.fetch_all(pool)",
        "let mut t = pool.try_begin().await?;",
        "let mut t = Acquire::begin(pool).await?;",
        "let mut c = Acquire::acquire(pool).await?;",
        "sqlx::query(\"create table t ()\").fetch_all(pool).await?;",
        "sqlx::query(\"drop table t\").fetch_all(pool).await?;",
        "sqlx::query(\"alter table t\").fetch_all(pool).await?;",
        "sqlx::query(\"grant select on t to r\").fetch_all(pool).await?;",
        "sqlx::query(\"revoke all on t from r\").fetch_all(pool).await?;",
        "sqlx::query(\"select setval('s', 1)\").fetch_all(pool).await?;",
        "sqlx::query(\"truncate t\").fetch_all(pool).await?;",
        "sqlx::query(\"copy t to stdout\").fetch_all(pool).await?;",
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
        "sqlx::query(READ2).bind(name(a)?).fetch_all(pool).await?;",
        "sqlx::query(\"select ')'\").fetch_all(pool).await?;",
        "let mut transaction = durable::begin(pool).await?;",
        "// pool.begin() in a comment",
    ] {
        let source = format!("{HEADER}{body}");
        assert_eq!(violations(&source), [""; 0], "{body}");
    }
}
