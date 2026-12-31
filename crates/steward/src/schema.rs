//! Whether the live database's protections are the release's. It reports and never repairs.

use geekofio_store::schema::{self, Change, Difference, Inventory, SchemaError};
use geekofio_store::text::hex;
use sqlx::PgPool;

use crate::failure::Failure;
use crate::report::Report;
use crate::text::{escape, say};

impl From<SchemaError> for Failure {
    fn from(error: SchemaError) -> Self {
        match error {
            SchemaError::Database(error) => error.into(),
            error => Self::Database(error.to_string()),
        }
    }
}

fn quoted(text: &str) -> String {
    format!("`{}`", escape(text))
}

/// An object's name, with the table it sits on apart from it.
fn named(object: &str) -> String {
    let (name, table) = match object.rsplit_once(" on ") {
        Some((name, table)) => (name, Some(table)),
        None => (object, None),
    };
    let name = match name.split_once(" running ") {
        Some((constraint, function)) => {
            format!("{} running {}", quoted(constraint), quoted(function))
        }
        None => quoted(name),
    };
    match table {
        Some(table) => format!("{name} on {}", quoted(table)),
        None => name,
    }
}

/// `PRIVILEGE on KIND NAME to ROLE`, as who may do what.
fn grant(object: &str, change: &Change) -> Option<String> {
    let (privilege, rest) = object.split_once(" on ")?;
    let (target, role) = rest.rsplit_once(" to ")?;
    let role = match role {
        "PUBLIC" => role.to_owned(),
        role => format!("role {}", quoted(role)),
    };
    let preposition = match privilege {
        "DELETE" | "SELECT" => " from",
        "INSERT" => " into",
        "CREATE" => " in",
        "EXECUTE" | "UPDATE" | "TRUNCATE" => "",
        _ => " on",
    };
    let target = match target.split_once(' ') {
        Some(("this", "database")) => "this database".to_owned(),
        Some((kind, name)) => format!("{kind} {}", quoted(name)),
        None => quoted(target),
    };
    let can = match change {
        Change::Unexpected => "can now",
        Change::Missing => "can no longer",
        Change::Property { live, .. } if live.as_deref() == Some("with grant option") => {
            "can now pass on the right to"
        }
        Change::Property { .. } => "can no longer pass on the right to",
    };
    Some(format!("{role} {can} {privilege}{preposition} {target}"))
}

fn trigger_state(state: &str) -> &'static str {
    match state {
        "disabled" => "is disabled",
        "replica" => "now runs only in a replica session",
        "origin" => "is now skipped by a replica session",
        _ => "now runs in a replica session too",
    }
}

fn property(
    difference: &Difference,
    property: &str,
    shipped: Option<&str>,
    live: Option<&str>,
) -> String {
    let kind = &difference.kind;
    let name = named(&difference.object);
    let value = |value: Option<&str>| value.map_or_else(|| "none".to_owned(), quoted);
    match (kind.as_str(), property, live) {
        (_, "state", Some(state)) if kind.ends_with("trigger") && kind != "event trigger" => {
            format!("{kind} {name} {}", trigger_state(state))
        }
        ("function", "source", _) => format!("function {name} has different source"),
        ("function", "security", Some(security)) => {
            format!("function {name} is now security {}", escape(security))
        }
        ("role", attribute, Some("yes")) => format!("role {name} now has {}", escape(attribute)),
        ("role", attribute, _) => format!("role {name} no longer has {}", escape(attribute)),
        (_, "owner", _) => format!(
            "{kind} {name} is owned by {}, not {}",
            value(live),
            value(shipped)
        ),
        _ => format!(
            "{kind} {name} has a different {}: {}, not {}",
            escape(property),
            value(live),
            value(shipped)
        ),
    }
}

/// One difference in plain words.
fn sentence(difference: &Difference) -> String {
    let Difference {
        kind,
        object,
        change,
    } = difference;
    let words = match (kind.as_str(), change) {
        ("grant", change) => grant(object, change),
        ("membership", change) => object.split_once(" in ").map(|(member, role)| {
            let now = match change {
                Change::Missing => "is no longer",
                _ => "is now",
            };
            format!("role {} {now} a member of {}", quoted(member), quoted(role))
        }),
        ("shared login", Change::Unexpected) => {
            let (login, other) = match object.strip_suffix(" as a role holder") {
                Some(login) => (login, "geekofio_role_holder"),
                None => (object.as_str(), "geekofio_steward"),
            };
            Some(format!(
                "role {} can act as both `geekofio_gateway` and `{other}`",
                quoted(login)
            ))
        }
        ("database", Change::Unexpected) => {
            Some("this database is now owned by one of the application's roles".to_owned())
        }
        ("outside view" | "outside materialized view" | "outside rule", Change::Unexpected) => kind
            .strip_prefix("outside ")
            .map(|what| format!("{what} {} reaches this release's tables", named(object))),
        ("outside function", Change::Unexpected) => Some(format!(
            "function {} runs as its owner, within reach of the application's roles",
            quoted(object)
        )),
        ("outside trigger", Change::Unexpected) => Some(format!(
            "trigger {} runs one of this release's functions",
            named(object)
        )),
        ("outside aggregate", Change::Unexpected) => Some(format!(
            "aggregate {} runs one of this release's functions",
            quoted(object)
        )),
        ("outside schema", Change::Unexpected) => {
            object.split_once(" owned by ").map(|(schema, role)| {
                format!(
                    "schema {} is owned by role {}",
                    quoted(schema),
                    quoted(role)
                )
            })
        }
        ("look-alike", Change::Unexpected) => object
            .split_once(' ')
            .map(|(what, name)| format!("an unexpected {what} {} exists", quoted(name))),
        _ => None,
    };
    words.unwrap_or_else(|| match change {
        Change::Missing => format!("{kind} {} is missing", named(object)),
        Change::Unexpected => format!("an unexpected {kind} {} exists", named(object)),
        Change::Property {
            property: name,
            shipped,
            live,
        } => property(difference, name, shipped.as_deref(), live.as_deref()),
    })
}

/// The differences under a heading for each kind. They arrive ordered by kind.
fn list(out: &mut Report<'_>, differences: &[Difference]) {
    for group in differences.chunk_by(|a, b| a.kind == b.kind) {
        if let Some(first) = group.first() {
            say!(out, "{} ({})", first.kind, group.len());
        }
        for difference in group {
            say!(out, "| {}", sentence(difference));
        }
    }
}

pub(crate) async fn check(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    let shipped = Inventory::expected()?;
    let differences = schema::check(pool, &shipped).await?;
    if differences.is_empty() {
        say!(
            out,
            "the database's protections match this release, fingerprint {}",
            hex(&shipped.fingerprint())
        );
        return Ok(());
    }
    list(out, &differences);
    Err(Failure::Differs(format!(
        "the database's protections DIFFER from this release: {} differences",
        differences.len()
    )))
}

pub(crate) async fn show(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    let live = schema::inventory(pool).await?;
    say!(out, "postgresql {}", live.major);
    for item in &live.items {
        let fields = [&item.kind, &item.object, &item.property, &item.value];
        say!(out, "| {}", fields.map(|field| escape(field)).join(" | "));
    }
    Ok(())
}

pub(crate) async fn fingerprint(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    let shipped = Inventory::expected()?;
    let live = schema::inventory(pool).await?;
    say!(
        out,
        "release  {}  PostgreSQL {}",
        hex(&shipped.fingerprint()),
        shipped.major
    );
    say!(
        out,
        "live     {}  PostgreSQL {}",
        hex(&live.fingerprint()),
        live.major
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(kind: &str, object: &str, change: Change) -> String {
        sentence(&Difference {
            kind: kind.to_owned(),
            object: object.to_owned(),
            change,
        })
    }

    fn changed(name: &str, shipped: &str, live: &str) -> Change {
        Change::Property {
            property: name.to_owned(),
            shipped: Some(shipped.to_owned()),
            live: Some(live.to_owned()),
        }
    }

    #[test]
    fn a_grant_says_who_can_do_what() {
        let cases = [
            (
                "DELETE on table geekofio.ledger_transaction to geekofio_gateway",
                Change::Unexpected,
                "role `geekofio_gateway` can now DELETE from table `geekofio.ledger_transaction`",
            ),
            (
                "SELECT on column geekofio.pilot_end.ended_by to geekofio_gateway",
                Change::Unexpected,
                "role `geekofio_gateway` can now SELECT from column `geekofio.pilot_end.ended_by`",
            ),
            (
                "INSERT on table geekofio.audit_entry to geekofio_gateway",
                Change::Missing,
                "role `geekofio_gateway` can no longer INSERT into table `geekofio.audit_entry`",
            ),
            (
                "UPDATE on table geekofio.audit_entry to geekofio_gateway",
                Change::Unexpected,
                "role `geekofio_gateway` can now UPDATE table `geekofio.audit_entry`",
            ),
            (
                "TRUNCATE on table geekofio.audit_entry to geekofio_gateway",
                Change::Unexpected,
                "role `geekofio_gateway` can now TRUNCATE table `geekofio.audit_entry`",
            ),
            (
                "EXECUTE on function geekofio.f(x text) to PUBLIC",
                Change::Unexpected,
                "PUBLIC can now EXECUTE function `geekofio.f(x text)`",
            ),
            (
                "CREATE on this database to geekofio_gateway",
                Change::Unexpected,
                "role `geekofio_gateway` can now CREATE in this database",
            ),
            (
                "SET on parameter session_replication_role to geekofio_gateway",
                Change::Unexpected,
                "role `geekofio_gateway` can now SET on parameter `session_replication_role`",
            ),
            (
                "INSERT on table geekofio.t to r",
                changed("granted", "yes", "with grant option"),
                "role `r` can now pass on the right to INSERT into table `geekofio.t`",
            ),
            (
                "INSERT on table geekofio.t to r",
                changed("granted", "with grant option", "yes"),
                "role `r` can no longer pass on the right to INSERT into table `geekofio.t`",
            ),
        ];
        for (object, change, words) in cases {
            assert_eq!(of("grant", object, change), words);
        }
    }

    #[test]
    fn a_role_says_what_it_now_has() {
        let gateway = "geekofio_gateway";
        for (kind, object, change, words) in [
            (
                "role",
                gateway,
                changed("login", "no", "yes"),
                "role `geekofio_gateway` now has login",
            ),
            (
                "role",
                gateway,
                changed("inherit", "yes", "no"),
                "role `geekofio_gateway` no longer has inherit",
            ),
            (
                "membership",
                "geekofio_gateway in geekofio_steward",
                Change::Unexpected,
                "role `geekofio_gateway` is now a member of `geekofio_steward`",
            ),
            (
                "membership",
                "a in b",
                Change::Missing,
                "role `a` is no longer a member of `b`",
            ),
            (
                "shared login",
                "both",
                Change::Unexpected,
                "role `both` can act as both `geekofio_gateway` and `geekofio_steward`",
            ),
            (
                "shared login",
                "both as a role holder",
                Change::Unexpected,
                "role `both` can act as both `geekofio_gateway` and `geekofio_role_holder`",
            ),
            (
                "database",
                "this database",
                Change::Unexpected,
                "this database is now owned by one of the application's roles",
            ),
            (
                "look-alike",
                "function public.lease_allowed()",
                Change::Unexpected,
                "an unexpected function `public.lease_allowed()` exists",
            ),
            (
                "outside view",
                "public.v",
                Change::Unexpected,
                "view `public.v` reaches this release's tables",
            ),
            (
                "outside materialized view",
                "public.m",
                Change::Unexpected,
                "materialized view `public.m` reaches this release's tables",
            ),
            (
                "outside rule",
                "r on public.t",
                Change::Unexpected,
                "rule `r` on `public.t` reaches this release's tables",
            ),
            (
                "outside function",
                "public.f()",
                Change::Unexpected,
                "function `public.f()` runs as its owner, within reach of the application's roles",
            ),
            (
                "outside trigger",
                "t on public.t",
                Change::Unexpected,
                "trigger `t` on `public.t` runs one of this release's functions",
            ),
            (
                "outside aggregate",
                "public.r(text)",
                Change::Unexpected,
                "aggregate `public.r(text)` runs one of this release's functions",
            ),
            (
                "outside schema",
                "x owned by geekofio_gateway",
                Change::Unexpected,
                "schema `x` is owned by role `geekofio_gateway`",
            ),
        ] {
            assert_eq!(of(kind, object, change), words);
        }
    }

    #[test]
    fn an_object_is_named_with_its_table() {
        let state = |live| changed("state", "always", live);
        let object = "audit_entry_is_final on geekofio.audit_entry";
        let trigger = "trigger `audit_entry_is_final` on `geekofio.audit_entry`";
        for (live, words) in [
            ("disabled", "is disabled"),
            ("replica", "now runs only in a replica session"),
            ("origin", "is now skipped by a replica session"),
            ("always", "now runs in a replica session too"),
        ] {
            assert_eq!(
                of("trigger", object, state(live)),
                format!("{trigger} {words}")
            );
        }
        assert_eq!(
            of(
                "constraint trigger",
                "k running RI_FKey_check_ins on geekofio.t",
                state("disabled")
            ),
            "constraint trigger `k` running `RI_FKey_check_ins` on `geekofio.t` is disabled"
        );
        assert_eq!(
            of("event trigger", "note", changed("state", "O", "D")),
            "event trigger `note` has a different state: `D`, not `O`"
        );
        assert_eq!(
            of("rule", "swallow on geekofio.t", Change::Unexpected),
            "an unexpected rule `swallow` on `geekofio.t` exists"
        );
        assert_eq!(
            of("table", "geekofio.t", Change::Missing),
            "table `geekofio.t` is missing"
        );
    }

    #[test]
    fn a_changed_property_is_said() {
        let f = "geekofio.f()";
        for (kind, change, words) in [
            (
                "function",
                changed("source", "a", "b"),
                "function `geekofio.f()` has different source",
            ),
            (
                "function",
                changed("security", "invoker", "definer"),
                "function `geekofio.f()` is now security definer",
            ),
            (
                "function",
                changed("owner", "(migrator)", "other"),
                "function `geekofio.f()` is owned by `other`, not `(migrator)`",
            ),
            (
                "function",
                Change::Property {
                    property: "settings".to_owned(),
                    shipped: Some("search_path=pg_catalog".to_owned()),
                    live: None,
                },
                "function `geekofio.f()` has a different settings: none, not \
                 `search_path=pg_catalog`",
            ),
        ] {
            assert_eq!(of(kind, f, change), words);
        }
    }

    #[test]
    fn a_check_that_cannot_run_says_why() {
        let lost = Failure::from(SchemaError::Database(sqlx::Error::PoolTimedOut)).report();
        assert_eq!(lost.0, crate::UNTRUSTED);
        assert!(
            lost.1.starts_with("the database could not be reached"),
            "{}",
            lost.1
        );
        let other = Failure::from(SchemaError::Version {
            expected: 19,
            live: 18,
        })
        .report();
        assert_eq!(other.0, crate::UNTRUSTED);
        assert!(
            other.1.contains("the server is PostgreSQL 18"),
            "{}",
            other.1
        );
    }

    #[test]
    fn a_name_from_the_database_cannot_draw_on_the_screen() {
        let words = of("table", "geekofio.\u{1b}[2J\n", Change::Unexpected);
        assert_eq!(
            words,
            r"an unexpected table `geekofio.\u{1b}[2J\u{a}` exists"
        );
    }

    #[test]
    fn differences_stand_under_their_kind() {
        let difference = |kind: &str, object: &str| Difference {
            kind: kind.to_owned(),
            object: object.to_owned(),
            change: Change::Missing,
        };
        let mut screen = Vec::new();
        let mut out = Report::new(None, &mut screen);
        list(
            &mut out,
            &[
                difference("index", "a"),
                difference("index", "b"),
                difference("table", "c"),
            ],
        );
        assert_eq!(
            out.text,
            "index (2)\n| index `a` is missing\n| index `b` is missing\n\
             table (1)\n| table `c` is missing\n"
        );
    }
}
