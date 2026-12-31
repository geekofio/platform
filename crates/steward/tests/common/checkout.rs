//! A charter checkout made for one test, removed when it is dropped.

#![allow(dead_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use geekofio_gateway::PolicyFiles;

pub const VERSION: &str = "v1.2.3";

pub struct Checkout {
    pub path: PathBuf,
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl Checkout {
    /// One commit that holds these policy files, tagged [`VERSION`] and checked out.
    pub fn with(files: PolicyFiles<'_>) -> Self {
        static MADE: AtomicU32 = AtomicU32::new(0);
        let made = MADE.fetch_add(1, Ordering::Relaxed);
        let name = format!("steward-checkout-{}-{made}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("policies")).unwrap();
        let checkout = Self { path };
        checkout.git(&["init", "--quiet"]);
        let each = [files.schema, files.permitted, files.autonomous];
        for (name, bytes) in PolicyFiles::NAMES.iter().zip(each) {
            checkout.write(name, bytes);
        }
        checkout.commit("first");
        checkout.git(&["tag", VERSION]);
        checkout
    }

    /// The files this build carries.
    pub fn carried() -> Self {
        Self::with(PolicyFiles::CARRIED)
    }

    pub fn write(&self, name: &str, bytes: &[u8]) {
        fs::write(self.path.join("policies").join(name), bytes).unwrap();
    }

    pub fn dir(&self) -> &str {
        self.path.to_str().unwrap()
    }

    /// Commits what is in the directory and checks the commit out. The object is written from a
    /// fixture's text, so that no identity is configured.
    pub fn commit(&self, message: &str) -> String {
        self.git(&["add", "--all"]);
        let tree = self.git(&["write-tree"]);
        let fixture = "Fixture <fixture@example.invalid> 0 +0000";
        let object = format!("tree {tree}\nauthor {fixture}\ncommitter {fixture}\n\n{message}\n");
        let id = self.git_with(&["hash-object", "-t", "commit", "-w", "--stdin"], &object);
        self.git(&["update-ref", "HEAD", &id]);
        id
    }

    pub fn git(&self, args: &[&str]) -> String {
        self.git_with(args, "")
    }

    fn git_with(&self, args: &[&str], input: &str) -> String {
        let mut child = git(&self.path)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }
}

/// Git with no configuration but the checkout's own.
fn git(path: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}
