//! Every write in the store goes through `durable`, as far as its source text can show.
//!
//! Outside `durable.rs`, nothing opens a transaction or takes a connection, and a statement
//! runs either on a variable named `transaction` or, if it reads, on the pool. This reads text,
//! not types: it cannot see a write made by a function that a `select` calls, a statement built
//! at run time, a `transaction` variable from elsewhere, or anything in `src/migration.rs`.

use std::fs;
use std::path::Path;

/// Under `src/`: the one module that opens transactions, and the migrator, which pins its own
/// connection.
const EXEMPT: [&str; 2] = ["durable.rs", "migration.rs"];

const OPENERS: [&str; 11] = [
    ".begin(",
    "::begin(",
    "begin_with",
    "try_begin",
    ".acquire(",
    "::acquire(",
    "try_acquire",
    ".detach(",
    "raw_sql",
    "::execute",
    "::fetch",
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

/// The value of `const name`, if it is defined once, as a string literal or a `concat!`.
fn constant<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("const {name}: ");
    let mut defined = source.match_indices(&needle);
    let (Some((start, _)), None) = (defined.next(), defined.next()) else {
        return None;
    };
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

/// Public functions that take a connection or a transaction `durable` did not open, on which a
/// write could commit on its own or without waiting for the disk.
fn handed_in(source: &str) -> Vec<String> {
    source
        .split("\npub ")
        .skip(1)
        .filter_map(|item| {
            let item = item.strip_prefix("async ").unwrap_or(item);
            let signature = item.strip_prefix("fn ")?.split_once('{')?.0;
            let (name, rest) = signature.split_once('(')?;
            let foreign = ["PgConnection", "sqlx::Transaction", "Transaction<"]
                .iter()
                .any(|kind| rest.contains(kind));
            foreign.then(|| format!("{name} takes a connection from its caller"))
        })
        .collect()
}

fn check(source: &Path, directory: &Path, checked: &mut Vec<String>, found: &mut Vec<String>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check(source, &path, checked, found);
            continue;
        }
        let name = path.strip_prefix(source).unwrap().to_str().unwrap();
        if EXEMPT.contains(&name) {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        let held = violations(&text).into_iter().chain(handed_in(&text));
        found.extend(held.map(|v| format!("{name}: {v}")));
        checked.push(name.to_owned());
    }
}

#[test]
fn every_write_goes_through_durable() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let (mut checked, mut found) = (Vec::new(), Vec::new());

    check(&source, &source, &mut checked, &mut found);

    assert_eq!(found, [""; 0]);
    for name in [
        "action.rs",
        "agents.rs",
        "approval.rs",
        "audit.rs",
        "charter.rs",
        "kinds.rs",
        "lease.rs",
        "ledger.rs",
        "pilot.rs",
        "reservation.rs",
        "stop.rs",
        "text.rs",
    ] {
        assert!(checked.iter().any(|one| one == name), "{name} was not read");
    }
}

#[test]
fn only_the_two_files_at_the_top_are_exempt() {
    let source = Path::new(env!("CARGO_TARGET_TMPDIR")).join("write_path");
    fs::create_dir_all(source.join("nested")).unwrap();
    for name in [
        "durable.rs",
        "migration.rs",
        "nested/durable.rs",
        "nested/migration.rs",
    ] {
        fs::write(source.join(name), "pool.begin()").unwrap();
    }
    let (mut checked, mut found) = (Vec::new(), Vec::new());

    check(&source, &source, &mut checked, &mut found);

    found.sort();
    assert_eq!(
        found,
        ["nested/durable.rs: .begin(", "nested/migration.rs: .begin("]
    );
}

const HEADER: &str = "const ADD: &str = \"insert into t values (1)\";
    const INSERT2: &str = concat!(\"insert into \", \"t values (2)\");
    const READ: &str = \"select 1\";
    const READ2: &str = concat!(\"select \", \"(2)\");
    const ALIAS: &str = READ;
    const TWICE: &str = \"select 1\";
    mod other { const TWICE: &str = \"delete from t\"; }\n";

fn found_in(body: &str) -> Vec<String> {
    violations(&format!("{HEADER}{body}"))
}

/// One case for each entry of `OPENERS`, which no other entry would find.
#[test]
fn each_way_to_open_a_transaction_or_run_past_one_is_found() {
    for (body, opener) in [
        ("pool.begin().await?;", ".begin("),
        ("Acquire::begin(pool).await?;", "::begin("),
        ("pool.begin_with(\"begin\").await?;", "begin_with"),
        ("pool.try_begin().await?;", "try_begin"),
        ("pool.acquire().await?;", ".acquire("),
        ("Acquire::acquire(pool).await?;", "::acquire("),
        ("pool.try_acquire();", "try_acquire"),
        ("connection.detach();", ".detach("),
        ("sqlx::raw_sql(READ)", "raw_sql"),
        ("sqlx::Executor::execute(pool, q).await?;", "::execute"),
        ("Query::execute(q, pool).await?;", "::execute"),
        ("sqlx::Executor::fetch_all(pool, q).await?;", "::fetch"),
        ("Query::fetch_one(q, pool).await?;", "::fetch"),
    ] {
        assert_eq!(found_in(body), [opener], "{body}");
    }
}

/// One case for each entry of `WRITES`, with no other entry in it.
#[test]
fn each_writing_word_is_found() {
    for statement in [
        "insert into t values (1)",
        "select 1 from t for update",
        "delete from t",
        "merge into t using u on true when matched then do nothing",
        "truncate t",
        "call p()",
        "select nextval('s')",
        "select setval('s', 1)",
        "copy t to stdout",
        "create table t ()",
        "drop table t",
        "alter table t owner to r",
        "grant select on t to r",
        "revoke select on t from r",
    ] {
        let body = format!("sqlx::query(\"{statement}\").fetch_all(pool).await?;");
        assert_eq!(found_in(&body), [".fetch_all(pool)"], "{statement}");
    }
}

#[test]
fn a_connection_taken_from_the_caller_is_found() {
    for item in [
        "pub async fn add(connection: &mut PgConnection) {}",
        "pub fn add(\n    open: &mut sqlx::Transaction<'_, Postgres>,\n) {}",
        "pub async fn add(open: &mut Transaction<'_, Postgres>) {}",
    ] {
        let source = format!("\n{item}\n");
        assert_eq!(
            handed_in(&source),
            ["add takes a connection from its caller"],
            "{item}"
        );
    }
    for item in [
        "pub async fn add(open: &mut Transaction) {}",
        "async fn add(connection: &mut PgConnection) {}",
        "pub(super) async fn add(connection: &mut PgConnection) {}",
        "pub async fn add(pool: &PgPool) { let _: &mut PgConnection; }",
    ] {
        assert_eq!(handed_in(&format!("\n{item}\n")), [""; 0], "{item}");
    }
}

#[test]
fn a_write_outside_durable_is_found() {
    for body in [
        "sqlx::query(ADD).execute(pool).await?;",
        "sqlx::query(READ).execute(pool).await?;",
        "sqlx::query(ADD).bind(1).execute(&self.pool).await?;",
        "sqlx::query_scalar(ADD).fetch_one(pool).await?;",
        "sqlx::query(ELSEWHERE).fetch_all(pool).await?;",
        "let q = sqlx::query(READ); q.fetch_all(pool).await?;",
        "insert.execute(pool).await?;",
        "sqlx::query(INSERT2).fetch_all(pool).await?;",
        "sqlx::query(ALIAS).fetch_all(pool).await?;",
        "sqlx::query(TWICE).fetch_all(pool).await?;",
        "async fn f(sql: &'static str) { sqlx::query(sql).fetch_all(pool).await?; }",
        "let sql = READ; sqlx::query(sql).fetch_all(pool).await?;",
        "sqlx::query(self.statement).fetch_all(pool).await?;",
        "sqlx::query(AssertSqlSafe(text)).fetch_all(pool).await?;",
        "sqlx::query(READ) } fn f(q: Query) { q.fetch_all(pool)",
        "pool.execute(ADD).await?;",
    ] {
        assert_ne!(found_in(body), [""; 0], "{body}");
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
        assert_eq!(found_in(body), [""; 0], "{body}");
    }
}
