//! `charter status` and `charter adopt`.

#[path = "common/checkout.rs"]
mod checkout;
mod common;

use std::fs;
use std::process::Command;

use checkout::{Checkout, VERSION};
use common::store::approval::AS_GATEWAY;
use common::store::audit::append;
use common::*;
use geekofio_gateway::PolicyFiles;
use geekofio_steward::{DONE, UNTRUSTED, URL_VARIABLE, USAGE};
use geekofio_store::charter::{self, InForce};
use geekofio_store::text::hex;
use sqlx::PgPool;

const NONE: &str = "no charter version is recorded as in force\n";
const WARNING: &str = "The record is kept for good. While it is the latest, a gateway with other \
                       policy files refuses every call.\n";
const SAME: &str = "this build carries the same policies\n";

const OTHER: PolicyFiles<'static> = PolicyFiles {
    schema: b"entity A;\n",
    permitted: b"permit;\n",
    autonomous: b"forbid;\n",
};

fn adopt<'a>(version: &'a str, checkout: &'a str) -> Vec<&'a str> {
    vec![
        "charter",
        "adopt",
        "--version",
        version,
        "--checkout",
        checkout,
        "--yes",
    ]
}

async fn nothing_recorded(pool: &PgPool) {
    assert_eq!(charter::in_force(pool).await.unwrap(), InForce::None);
}

/// Refused for `why`, with nothing shown and nothing written.
async fn refuses(pool: &PgPool, line: &[&str], why: &str) {
    let output = refused(pool, line, why).await;
    assert!(
        output.err.starts_with("nothing was written: "),
        "{output:?}"
    );
    assert_eq!(output.out, "", "{output:?}");
    nothing_recorded(pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_release_is_recorded_shown_and_logged(pool: PgPool) {
    migrate(&pool).await;
    assert_eq!(done(&pool, &["charter", "status"]).await, NONE);
    let checkout = Checkout::carried();
    let commit = checkout.git(&["rev-parse", "HEAD"]);
    let policies = PolicyFiles::CARRIED.sha256();
    let shown = format!("  commit    {commit}\n  policies  {}\n", hex(&policies));

    let out = done(&pool, &adopt(VERSION, checkout.dir())).await;

    assert_eq!(
        out,
        format!(
            "charter adopt: record {VERSION} as in force\n{shown}{SAME}{WARNING}sending\n\
             done. {VERSION} is in force.\n"
        )
    );
    let InForce::Recorded {
        version,
        commit: stored,
        policies: hash,
    } = charter::in_force(&pool).await.unwrap()
    else {
        panic!("nothing recorded");
    };
    assert_eq!(
        (version.as_str(), hex(&stored), hash),
        (VERSION, commit, policies)
    );
    let by = charter::record(&pool).await.unwrap().unwrap().by;
    assert_eq!(
        done(&pool, &["charter", "status"]).await,
        format!("charter in force: {VERSION}\n{shown}  recorded by {by}\n{SAME}")
    );
    append(&pool).await;
    done(&pool, &["audit", "verify"]).await;
}

#[sqlx::test(migrations = false)]
async fn policies_other_than_the_builds_are_told_apart(pool: PgPool) {
    migrate(&pool).await;
    let checkout = Checkout::with(OTHER);
    let other = format!(
        "this build carries OTHER policies: {}\n",
        hex(&PolicyFiles::CARRIED.sha256())
    );

    let out = done(&pool, &adopt(VERSION, checkout.dir())).await;

    assert!(out.contains(&hex(&OTHER.sha256())), "{out}");
    assert!(out.contains(&other), "{out}");
    let status = done(&pool, &["charter", "status"]).await;
    assert!(status.contains(&hex(&OTHER.sha256())), "{status}");
    assert!(status.ends_with(&other), "{status}");
}

#[sqlx::test(migrations = false)]
async fn a_second_release_takes_the_firsts_place(pool: PgPool) {
    migrate(&pool).await;
    let checkout = Checkout::carried();
    done(&pool, &adopt(VERSION, checkout.dir())).await;
    checkout.write("permitted.cedar", b"permit;\n");
    checkout.commit("second");
    checkout.git(&["tag", "v2.0.0"]);

    done(&pool, &adopt("v2.0.0", checkout.dir())).await;

    let status = done(&pool, &["charter", "status"]).await;
    assert!(status.starts_with("charter in force: v2.0.0\n"), "{status}");
}

#[sqlx::test(migrations = false)]
async fn without_yes_nothing_is_recorded(pool: PgPool) {
    migrate(&pool).await;
    let checkout = Checkout::carried();
    let mut line = adopt(VERSION, checkout.dir());
    line.pop();

    let output = refused(&pool, &line, "add --yes").await;

    assert!(output.out.ends_with(WARNING), "{output:?}");
    nothing_recorded(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_tag_the_checkout_lacks_or_is_not_at_is_refused(pool: PgPool) {
    migrate(&pool).await;
    let checkout = Checkout::carried();
    let first = checkout.git(&["rev-parse", "HEAD"]);
    refuses(&pool, &adopt("v9.0.0", checkout.dir()), "has no tag v9.0.0").await;
    // The policy files are the same, and only the commit is not the tag's.
    checkout.write("README.md", b"later\n");
    fs::write(checkout.path.join("notes"), "later").unwrap();
    checkout.commit("second");

    let not_at = "is not at v1.2.3";
    refuses(&pool, &adopt(VERSION, checkout.dir()), not_at).await;

    checkout.git(&["update-ref", "HEAD", &first]);
    done(&pool, &adopt(VERSION, checkout.dir())).await;
}

#[sqlx::test(migrations = false)]
async fn a_branch_named_like_the_tag_is_no_tag(pool: PgPool) {
    migrate(&pool).await;
    let checkout = Checkout::carried();
    let commit = checkout.git(&["rev-parse", "HEAD"]);
    checkout.git(&["update-ref", "refs/heads/refs/tags/v2.0.0", &commit]);
    // Git's own lookup takes the branch for the tag.
    assert_eq!(
        checkout.git(&["rev-parse", "refs/tags/v2.0.0^{commit}"]),
        commit
    );

    refuses(&pool, &adopt("v2.0.0", checkout.dir()), "has no tag v2.0.0").await;

    checkout.git(&["tag", "v2.0.0"]);
    done(&pool, &adopt("v2.0.0", checkout.dir())).await;
}

#[sqlx::test(migrations = false)]
async fn a_tag_with_a_message_is_the_commit_it_names(pool: PgPool) {
    migrate(&pool).await;
    let checkout = Checkout::carried();
    let commit = checkout.git(&["rev-parse", "HEAD"]);
    let object = format!(
        "object {commit}\ntype commit\ntag v2.0.0\n\
         tagger Fixture <fixture@example.invalid> 0 +0000\n\nrelease\n"
    );
    fs::write(checkout.path.join("tag"), object).unwrap();
    let id = checkout.git(&["hash-object", "-t", "tag", "-w", "tag"]);
    checkout.git(&["update-ref", "refs/tags/v2.0.0", &id]);

    let out = done(&pool, &adopt("v2.0.0", checkout.dir())).await;

    assert!(out.contains(&commit), "{out}");
}

#[sqlx::test(migrations = false)]
async fn a_changed_policy_file_is_refused_whatever_git_status_says(pool: PgPool) {
    migrate(&pool).await;
    for name in PolicyFiles::NAMES {
        let checkout = Checkout::carried();
        let path = format!("policies/{name}");
        let dirty = format!("{path} has local changes");
        let kept = fs::read(checkout.path.join(&path)).unwrap();
        let changed = [&kept[..], b"\n"].concat();

        // In the working tree, with git told not to look.
        checkout.git(&["update-index", "--assume-unchanged", &path]);
        checkout.write(name, &changed);
        assert_eq!(checkout.git(&["status", "--porcelain"]), "");
        refuses(&pool, &adopt(VERSION, checkout.dir()), &dirty).await;

        // Staged, with the file put back.
        checkout.git(&["update-index", "--no-assume-unchanged", &path]);
        checkout.git(&["add", &path]);
        checkout.write(name, &kept);
        refuses(&pool, &adopt(VERSION, checkout.dir()), &dirty).await;

        fs::remove_file(checkout.path.join(&path)).unwrap();
        let unread = format!("cannot read {path}");
        refuses(&pool, &adopt(VERSION, checkout.dir()), &unread).await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_replaced_object_does_not_stand_in_for_the_releases(pool: PgPool) {
    migrate(&pool).await;
    let checkout = Checkout::carried();
    let blob = checkout.git(&["rev-parse", "HEAD:policies/permitted.cedar"]);
    fs::write(checkout.path.join("other"), "permit;\n").unwrap();
    let other = checkout.git(&["hash-object", "-w", "other"]);
    checkout.git(&["replace", &blob, &other]);
    checkout.write("permitted.cedar", b"permit;\n");

    let dirty = "policies/permitted.cedar has local changes";
    refuses(&pool, &adopt(VERSION, checkout.dir()), dirty).await;
}

#[sqlx::test(migrations = false)]
async fn only_the_top_of_a_checkout_that_holds_the_files_is_read(pool: PgPool) {
    migrate(&pool).await;
    let checkout = Checkout::carried();
    let inner = checkout.path.join("policies");
    let inner = inner.to_str().unwrap();
    let top = "is not the top of a git checkout";
    refuses(&pool, &adopt(VERSION, inner), top).await;
    refuses(&pool, &adopt(VERSION, "/"), top).await;

    fs::remove_file(checkout.path.join("policies/autonomous.cedar")).unwrap();
    checkout.commit("without");
    checkout.git(&["tag", "v2.0.0"]);
    let held = "the commit holds no policies/autonomous.cedar";
    refuses(&pool, &adopt("v2.0.0", checkout.dir()), held).await;

    checkout.git(&["update-ref", "-d", "HEAD"]);
    let none = "has no commit checked out";
    refuses(&pool, &adopt(VERSION, checkout.dir()), none).await;
}

#[sqlx::test(migrations = false)]
async fn with_no_checkout_named_the_builds_own_is_read(pool: PgPool) {
    migrate(&pool).await;
    let line = ["charter", "adopt", "--version", "v999.999.999", "--yes"];

    refuses(&pool, &line, "/../../charter has no tag v999.999.999").await;
}

/// The program as git's own variables would point it elsewhere.
#[sqlx::test(migrations = false)]
async fn gits_variables_do_not_choose_the_repository(pool: PgPool) {
    migrate(&pool).await;
    let checkout = Checkout::carried();

    let output = Command::new(env!("CARGO_BIN_EXE_geekofio-steward"))
        .args(adopt(VERSION, checkout.dir()))
        .env(URL_VARIABLE, url(&pool))
        .env("GIT_DIR", "/nonexistent")
        .env("GIT_INDEX_FILE", "/nonexistent")
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(i32::from(DONE)), "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn a_version_that_is_no_release_tag_is_a_usage_error(pool: PgPool) {
    migrate(&pool).await;

    for version in ["main", "1.2.3", "v1.2", "--upload-pack=x"] {
        let output = tool(&pool, &["charter", "adopt", "--version", version]).await;
        assert_eq!(output.code, USAGE, "{output:?}");
    }
    nothing_recorded(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_record_that_cannot_be_read_is_not_called_none(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "revoke select on geekofio.charter_in_force from geekofio_steward",
    )
    .await;

    let output = untrusted(&pool, &["charter", "status"], "permission denied").await;

    assert_eq!(output.out, "", "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn a_write_the_database_turns_down_is_not_reported_as_done(pool: PgPool) {
    migrate(&pool).await;
    plant(&pool, "charter_in_force", "raise exception 'no';").await;
    let checkout = Checkout::carried();

    let output = tool(&pool, &adopt(VERSION, checkout.dir())).await;

    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(!output.out.contains("done."), "{output:?}");
    nothing_recorded(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn the_gateways_role_is_not_let_run_it(pool: PgPool) {
    migrate(&pool).await;
    let checkout = Checkout::carried();

    let output = tool_with(AS_GATEWAY, &url(&pool), &adopt(VERSION, checkout.dir())).await;

    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(output.err.contains("not geekofio_steward"), "{output:?}");
    nothing_recorded(&pool).await;
}

// A gateway refuses everything until a release is in force, on a test instance too.
#[sqlx::test(migrations = false)]
async fn a_test_instances_store_records_a_release(pool: PgPool) {
    migrate(&pool).await;
    geekofio_store::instance::mark(&pool).await.unwrap();
    let checkout = Checkout::carried();

    done(&pool, &adopt(VERSION, checkout.dir())).await;

    let recorded = charter::in_force(&pool).await.unwrap();
    assert!(
        matches!(&recorded, InForce::Recorded { version, .. } if version == VERSION),
        "{recorded:?}"
    );
}
