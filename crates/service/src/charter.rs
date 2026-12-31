//! The gateway decides only while the charter a person recorded as in force has the policy
//! files its engine was built from. The record is read every time it matters.

use geekofio_gateway::{Engine, EngineError, PolicyFiles};
use geekofio_store::charter::{self, InForce};
use geekofio_store::text::hex;
use sqlx::PgExecutor;

use crate::TooFewKeyConnections;

/// Why there is no gateway.
#[derive(Debug, thiserror::Error)]
pub enum ConstructionError {
    #[error("the policy file {0} is not UTF-8")]
    NotText(&'static str),
    #[error(transparent)]
    Policies(#[from] EngineError),
    #[error(transparent)]
    KeyConnections(#[from] TooFewKeyConnections),
}

/// An engine and the hash of the very bytes it was built from.
pub(crate) struct Policies {
    pub(crate) engine: Engine,
    sha256: [u8; 32],
}

impl Policies {
    pub(crate) fn load(files: PolicyFiles<'_>) -> Result<Self, ConstructionError> {
        let [schema, permitted, autonomous] = PolicyFiles::NAMES;
        let text =
            |bytes, name| std::str::from_utf8(bytes).map_err(|_| ConstructionError::NotText(name));
        let engine = Engine::new(
            text(files.schema, schema)?,
            text(files.permitted, permitted)?,
            text(files.autonomous, autonomous)?,
        )?;
        Ok(Self {
            engine,
            sha256: files.sha256(),
        })
    }

    /// Why the record does not let these policies decide, if it does not.
    pub(crate) async fn in_force(&self, executor: impl PgExecutor<'_>) -> Result<(), String> {
        match charter::in_force(executor).await {
            Ok(InForce::Recorded { policies, .. }) if policies == self.sha256 => Ok(()),
            Ok(InForce::Recorded { policies, .. }) => Err(format!(
                "the record names policy files {}, this gateway has {}",
                hex(&policies),
                hex(&self.sha256)
            )),
            Ok(InForce::None) => Err("none is recorded".to_owned()),
            Err(error) => Err(format!("the record could not be read: {error}")),
        }
    }
}
