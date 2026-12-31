//! Nothing in the database can make the screen read as something else.

mod common;

use common::store::approval::*;
use common::*;
use serde_json::json;
use sqlx::PgPool;

/// Clears the screen, returns to column 0 over the id, reverses what follows, hides inside a
/// word and fakes a second request, by C0, the single-byte CSI and Unicode.
const HOSTILE: &str = "a\u{1b}[2J\u{9b}2J\rrequest 99  intact\u{202e}00.001$\u{2067}pa\u{200b}y\
                       \u{feff}\u{2028}\u{7f}\u{85}\t\nrequest 99  intact\n  digest    00";

const ESCAPED: &str = concat!(
    r"a\u{1b}[2J\u{9b}2J\u{d}request 99  intact\u{202e}00.001$\u{2067}pa\u{200b}y",
    r"\u{feff}\u{2028}\u{7f}\u{85}\u{9}\u{a}request 99  intact\u{a}  digest    00"
);

/// A row as raw SQL writes it, whose digest is not of its fields.
async fn planted(pool: &PgPool, chain: &[&str], action: &str, resource: &str, note: &str) {
    let context = json!([[null, "record", 1], ["note", "string", note]]).to_string();
    sqlx::query(
        "insert into geekofio.approval_request
            (expires_at, chain, action, resource, context, digest)
         values (now() + interval '1 day', $1, $2, $3, $4::json, decode(repeat('00', 32), 'hex'))",
    )
    .bind(chain)
    .bind(action)
    .bind(resource)
    .bind(context)
    .execute(pool)
    .await
    .unwrap();
}

/// The values printed beside `label`, its wrapped lines joined.
fn joined(out: &str, label: &str) -> String {
    let start = format!("  {label:<10}| ");
    let mut lines = out.lines().skip_while(|line| !line.starts_with(&start));
    let first = lines
        .next()
        .unwrap_or_else(|| panic!("no {label} in {out}"));
    let mut value = first[start.len()..].to_owned();
    value.extend(lines.map_while(|line| line.strip_prefix("            | ")));
    value
}

/// Only printable ASCII and newlines, and no line starts as a value chose.
fn assert_clean(out: &str) {
    assert!(
        out.bytes()
            .all(|b| b == b'\n' || (b' '..=b'~').contains(&b)),
        "{out:?}"
    );
    for line in out.lines() {
        assert!(line.len() <= 80 || line.starts_with("  ALTERED"), "{line}");
        assert!(!line.starts_with("request 99"), "{out}");
    }
}

#[sqlx::test(migrations = false)]
async fn nothing_hostile_reaches_the_screen(pool: PgPool) {
    migrate(&pool).await;
    planted(&pool, &[HOSTILE, HOSTILE], HOSTILE, HOSTILE, HOSTILE).await;
    for line in [&["pending"][..], &["show", "1"], &["show", "1", "--full"]] {
        let out = done(&pool, line).await;
        assert_clean(&out);
        for label in ["chain", "  then", "action", "resource"] {
            assert_eq!(joined(&out, label), ESCAPED, "{label}");
        }
        let context = format!(r#"{{"note": "{ESCAPED}"}}"#);
        assert_eq!(joined(&out, "context"), context);
    }
    let zeros = "0".repeat(64);
    let output = refused(&pool, &["approve", "1", "--digest", &zeros], "altered").await;
    assert_clean(&output.out);
    assert_clean(&output.err);
}

#[sqlx::test(migrations = false)]
async fn what_differs_reads_differently(pool: PgPool) {
    migrate(&pool).await;
    let spellings = [
        "pay",
        "pa\u{200b}y",
        "pa\u{200d}y",
        "p\u{430}y",
        r"pa\u{200b}y",
        "pay ",
        "pay  ",
        " pay",
    ];
    for spelling in spellings {
        planted(&pool, &[spelling], spelling, spelling, spelling).await;
    }
    let mut seen = std::collections::BTreeSet::new();
    for id in 1..=spellings.len() {
        let out = done(&pool, &["show", &id.to_string()]).await;
        assert_clean(&out);
        let fields = ["chain", "action", "resource", "context"].map(|label| joined(&out, label));
        // As the eye reads it, where a space at the end of a line is not there.
        for (place, field) in fields.into_iter().enumerate() {
            assert!(seen.insert((place, field.trim().to_owned())), "{out}");
        }
    }
}

#[sqlx::test(migrations = false)]
async fn a_long_request_has_no_digest_until_all_of_it_is_shown(pool: PgPool) {
    migrate(&pool).await;
    let long = format!("{}END", "x".repeat(2000));
    let gateway = session(&pool, AS_GATEWAY).await;
    let mut action = publish();
    action.context = context(json!({ "note": long }));
    let id = file(&gateway, &action).await.0.to_string();

    let cut = format!(r#"{{"note": "{long}"}}"#).len() - 512;
    let withheld = format!("withheld until all of it is shown: show {id} --full");
    for line in [&["pending"][..], &["show", &id]] {
        let out = done(&pool, line).await;
        assert!(
            out.contains(&format!("[cut: {cut} more characters]")),
            "{out}"
        );
        assert!(!out.contains("END"), "{out}");
        assert!(out.contains(&withheld), "{out}");
        assert_clean(&out);
    }
    let out = done(&pool, &["show", &id, "--full"]).await;
    assert_clean(&out);
    assert_eq!(joined(&out, "context"), format!(r#"{{"note": "{long}"}}"#));
    assert!(!out.contains("[cut"), "{out}");
    let digest = value(&out, "  digest    ");
    assert_eq!(digest.len(), 64);
    done(&pool, &["approve", &id, "--digest", digest, "--yes"]).await;
}

/// How many of the fields themselves are cut, leaving out their repetition.
fn cuts(out: &str) -> usize {
    let fields = out.split_once("  again, above the digest:").unwrap().0;
    fields.matches("more characters]").count()
}

/// Files an intact request with these names, and returns its number.
async fn filed(
    gateway: &PgPool,
    chain: &[&str],
    action: &str,
    resource: &str,
    note: &str,
) -> String {
    let filed = Action {
        chain: chain.iter().map(|id| uid("Agent", id)).collect(),
        action: uid("Action", action),
        resource: uid("Export", resource),
        context: context(json!({ "note": note })),
    };
    file(gateway, &filed).await.0.to_string()
}

/// What a terminal still shows once everything above has scrolled away.
fn tail(out: &str) -> String {
    let lines: Vec<&str> = out.lines().collect();
    lines[lines.len().saturating_sub(20)..].join("\n")
}

#[sqlx::test(migrations = false)]
async fn what_the_digest_decides_is_repeated_beside_it(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let note = "n".repeat(60_000);
    let huge = filed(&gateway, &["root", "worker"], "publish", "q3", &note).await;
    let long = "z".repeat(20_000);
    let long = long.as_str();
    let wide = filed(&gateway, &["root", long], long, long, &note).await;

    // Three lines of it are repeated whole.
    let three = "r".repeat(150);
    let tall = filed(&gateway, &["root"], "publish", &three, &note).await;
    let end = tail(&done(&pool, &["show", &tall, "--full"]).await);
    let repeated = joined(&end, "resource");
    assert_eq!(repeated, format!(r#"Geekofio::Export::"{three}""#));

    let context = format!(r#"{{"note": "{note}"}}"#).len().div_ceil(64);
    let out = done(&pool, &["show", &huge, "--full"]).await;
    assert!(out.lines().count() > 900, "{}", out.lines().count());
    let end = tail(&out);
    for expected in [
        &format!("  request   {huge}\n"),
        r#"  acting    | Geekofio::Agent::"worker""#,
        r#"  action    | Geekofio::Action::"publish""#,
        r#"  resource  | Geekofio::Export::"q3""#,
        &format!("  context   {context} lines in all\n"),
        "  digest    ",
    ] {
        assert!(end.contains(expected), "{expected:?} not in {end}");
    }

    let end = tail(&done(&pool, &["show", &wide, "--full"]).await);
    assert!(end.contains(&format!("  request   {wide}\n")), "{end}");
    for label in ["acting", "action", "resource"] {
        assert!(end.contains(&format!("  {label:<10}| Geekofio::")), "{end}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_value_cut_in_the_repeat_keeps_its_end_and_says_what_it_left_out(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let long = format!("{}THE-END", "a".repeat(400));
    let id = filed(&gateway, &["root"], "publish", &long, "n").await;
    let out = done(&pool, &["show", &id, "--full"]).await;
    let resource = format!(r#"Geekofio::Export::"{long}""#);
    let expected = format!(
        "  resource  | {}\n            | {}\n            [cut: {} more characters]\n            \
         | {}\n  context   ",
        &resource[..64],
        &resource[64..128],
        resource.len() - 192,
        &resource[resource.len() - 64..],
    );
    let again = out.split_once("  again, above the digest:\n").unwrap().1;
    assert!(again.contains(&expected), "{expected}\nnot in\n{again}");

    // One of three lines is repeated whole.
    let three = "r".repeat(192 - r#"Geekofio::Export::"""#.len());
    let id = filed(&gateway, &["root"], "publish", &three, "n").await;
    let out = done(&pool, &["show", &id]).await;
    let again = out.split_once("  again, above the digest:\n").unwrap().1;
    assert!(!again.contains("[cut"), "{again}");
}

#[sqlx::test(migrations = false)]
async fn each_long_field_is_cut_and_counted(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let long = "y".repeat(600);
    let long = long.as_str();
    let short = "ok";
    let cut = [
        filed(&gateway, &[long], short, short, short).await,
        filed(&gateway, &[short], long, short, short).await,
        filed(&gateway, &[short], short, long, short).await,
        filed(&gateway, &[short], short, short, long).await,
    ];
    for id in &cut {
        let out = done(&pool, &["show", id]).await;
        assert_eq!(cuts(&out), 1, "{out}");
        assert!(out.contains("withheld"), "{out}");
    }
    let many = filed(&gateway, &[short; 11], short, short, short).await;
    let out = done(&pool, &["show", &many]).await;
    assert!(out.contains("[cut: 3 more agents]"), "{out}");
    assert_eq!(out.matches("  then    | ").count(), 7, "{out}");
    assert!(out.contains("withheld"), "{out}");
    let out = done(&pool, &["show", &many, "--full"]).await;
    assert_eq!(out.matches("  then    | ").count(), 10, "{out}");
    assert!(!out.contains("withheld") && !out.contains("[cut"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn two_values_cut_are_still_something_cut(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let long = "y".repeat(600);
    let long = long.as_str();
    let short = "ok";
    let cut = [
        filed(&gateway, &[long, long], short, short, short).await,
        filed(&gateway, &[long], long, short, short).await,
        filed(&gateway, &[long], short, long, short).await,
        filed(&gateway, &[long], short, short, long).await,
    ];
    for id in &cut {
        let out = done(&pool, &["show", id]).await;
        assert_eq!(cuts(&out), 2, "{out}");
        assert!(out.contains("withheld"), "{out}");
    }
}

#[sqlx::test(migrations = false)]
async fn an_agents_name_is_escaped_wherever_it_is_listed(pool: PgPool) {
    migrate(&pool).await;
    common::store::any::seed(&pool).await;
    sqlx::query(
        "insert into geekofio.agent (uid, expires_at, kind_id)
         select $1, now() + interval '1 day', k.id from geekofio.agent_kind k",
    )
    .bind("a\u{1b}[2J\r\nactive\u{202e}")
    .execute(&pool)
    .await
    .unwrap();
    for line in [&["agents"][..], &["status"]] {
        let out = done(&pool, line).await;
        assert_clean(&out);
        assert!(
            out.contains(r"| a\u{1b}[2J\u{d}\u{a}active\u{202e}"),
            "{out}"
        );
    }
}
