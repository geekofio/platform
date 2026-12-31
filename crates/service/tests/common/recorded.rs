//! What the steward has recorded as in force, and gateways over other policy files.

use geekofio_gateway::{DenyReason, PolicyFiles};
use geekofio_service::Gateway;
use geekofio_store::charter::{self, Release};

use super::charter::charter_file;
use super::held::overtaken;
use super::*;

pub const NONE: &str = "none is recorded";

/// The charter's three policy files as text, for a test to change.
pub struct Sources {
    pub schema: String,
    pub permitted: String,
    pub autonomous: String,
}

impl Sources {
    pub fn charter() -> Self {
        Self {
            schema: charter_file("schema.cedarschema"),
            permitted: charter_file("permitted.cedar"),
            autonomous: charter_file("autonomous.cedar"),
        }
    }

    pub fn files(&self) -> PolicyFiles<'_> {
        PolicyFiles {
            schema: self.schema.as_bytes(),
            permitted: self.permitted.as_bytes(),
            autonomous: self.autonomous.as_bytes(),
        }
    }
}

impl World {
    /// The steward records the release with these policy files as in force.
    pub async fn record(&self, files: PolicyFiles<'_>) {
        self.record_hash(files.sha256()).await;
    }

    pub async fn record_hash(&self, policies: [u8; 32]) {
        let release = Release {
            version: "v1.0.0".to_owned(),
            commit: [1; 20],
            policies,
        };
        charter::adopt(&self.steward, &release).await.unwrap();
    }

    /// A gateway over the charter with one action forbidden besides, recorded as in force,
    /// so that a policy refuses a call that everything ahead of the engine lets by.
    pub async fn forbidding(&self, action: &str) -> Gateway {
        let forbid =
            format!("forbid (principal, action == Geekofio::Action::\"{action}\", resource);");
        let mut sources = Sources::charter();
        for set in [&mut sources.permitted, &mut sources.autonomous] {
            *set = format!("{set}\n{forbid}");
        }
        self.recorded_gateway(&sources).await
    }

    /// A gateway over `sources`, which the steward records as in force.
    pub async fn recorded_gateway(&self, sources: &Sources) -> Gateway {
        self.record(sources.files()).await;
        Gateway::new(sources.files(), self.books.clone(), config()).unwrap()
    }
}

pub fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn own() -> [u8; 32] {
    PolicyFiles::CARRIED.sha256()
}

pub fn one_byte_off() -> [u8; 32] {
    let mut other = own();
    other[31] ^= 1;
    other
}

pub fn differs(recorded: [u8; 32], gateway: [u8; 32]) -> String {
    format!(
        "the record names policy files {}, this gateway has {}",
        hex(recorded),
        hex(gateway)
    )
}

pub fn no_charter(case: &str) -> DenyReason {
    DenyReason::NoCharterInForce {
        message: case.to_owned(),
    }
}

pub fn overtaken_by(case: &str) -> DenyReason {
    overtaken(&format!("no matching charter is in force: {case}"))
}

/// What only the tables' owner can do, and no release has ever been recorded after it.
pub const FORGET: &str = "
    alter table geekofio.charter_in_force disable trigger charter_in_force_is_final;
    delete from geekofio.charter_in_force;
    alter table geekofio.charter_in_force enable always trigger charter_in_force_is_final";
