//! The policy files of a charter checkout, taken only when they are a release's own.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use geekofio_gateway::PolicyFiles;
use geekofio_store::charter::Release;

use crate::failure::Failure;
use crate::text::escape;

/// The charter submodule of the source this program was built from.
pub(crate) const BUILT_WITH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../charter");

fn refused(why: impl std::fmt::Display) -> Failure {
    Failure::Refused(format!("nothing was written: {why}"))
}

/// What git prints in `checkout`. Its `GIT_` variables are dropped, any of which can point it
/// at another repository, and replacement objects are not followed.
fn git(checkout: &Path, args: &[&str]) -> Result<Option<Vec<u8>>, Failure> {
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    let output = command
        .arg("-C")
        .arg(checkout)
        .arg("--no-replace-objects")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| refused(format_args!("cannot run git: {}", error.kind())))?;
    Ok(output.status.success().then_some(output.stdout))
}

/// The object `name` stands for, if there is one.
fn object(checkout: &Path, name: &str) -> Result<Option<String>, Failure> {
    let printed = git(checkout, &["rev-parse", "--verify", "--quiet", name])?;
    Ok(printed.map(|id| String::from_utf8_lossy(&id).trim().to_owned()))
}

fn commit(id: &str) -> Option<[u8; 20]> {
    let mut bytes = [0; 20];
    if id.len() != 40 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    for (at, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(id.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    Some(bytes)
}

/// The release `version` as `checkout` holds it. The checkout must be at the commit the tag
/// names, and each policy file must be that commit's, byte for byte.
pub(crate) fn release(checkout: &Path, version: &str) -> Result<Release, Failure> {
    let shown = escape(&checkout.display().to_string());
    // Empty only at the top, so that the tags of a repository around it are never read.
    let prefix = git(checkout, &["rev-parse", "--show-prefix"])?;
    if prefix.is_none_or(|prefix| prefix.trim_ascii() != b"") {
        return Err(refused(format_args!(
            "{shown} is not the top of a git checkout"
        )));
    }
    let head = object(checkout, "HEAD^{commit}")?
        .ok_or_else(|| refused(format_args!("{shown} has no commit checked out")))?;
    let tag = format!("refs/tags/{version}");
    let untagged = || refused(format_args!("{shown} has no tag {version}"));
    // `rev-parse` takes a branch of the same name when there is no such tag.
    git(checkout, &["show-ref", "--verify", "--quiet", &tag])?.ok_or_else(untagged)?;
    let tagged = object(checkout, &format!("{tag}^{{commit}}"))?.ok_or_else(untagged)?;
    if tagged != head {
        return Err(refused(format_args!(
            "{shown} is not at {version}: the tag is another commit than the one checked out"
        )));
    }
    let [schema, permitted, autonomous] =
        PolicyFiles::NAMES.map(|name| committed(checkout, &head, name));
    let (schema, permitted, autonomous) = (schema?, permitted?, autonomous?);
    let policies = PolicyFiles {
        schema: &schema,
        permitted: &permitted,
        autonomous: &autonomous,
    };
    Ok(Release {
        version: version.to_owned(),
        commit: commit(&head)
            .ok_or_else(|| refused(format_args!("{shown} names its commits in another form")))?,
        policies: policies.sha256(),
    })
}

/// The bytes of a policy file, refused if the file or what is staged for it differs from the
/// commit. `git status` is not asked, since an index can be told to overlook a change.
fn committed(checkout: &Path, head: &str, name: &str) -> Result<Vec<u8>, Failure> {
    let path = format!("policies/{name}");
    let held = format!("{head}:{path}");
    let blob = git(checkout, &["cat-file", "blob", &held])?
        .ok_or_else(|| refused(format_args!("the commit holds no {path}")))?;
    let found = fs::read(checkout.join(&path))
        .map_err(|error| refused(format_args!("cannot read {path}: {}", error.kind())))?;
    let staged = object(checkout, &format!(":{path}"))?;
    if found != blob || staged != object(checkout, &held)? {
        return Err(refused(format_args!("{path} has local changes")));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_forty_hex_digits_are_a_commit() {
        let id = "000102030405060708090a0b0c0d0e0f10111213";
        let bytes = std::array::from_fn(|at| u8::try_from(at).unwrap());
        assert_eq!(commit(id), Some(bytes));
        for other in [
            "",
            &id[..38],
            &id[..39],
            &format!("{id}00"),
            &id.replace("13", "+3"),
        ] {
            assert_eq!(commit(other), None, "{other}");
        }
    }
}
