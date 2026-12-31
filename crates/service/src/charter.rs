//! The gateway decides only while the charter a person recorded as in force has the policy
//! files its engine was built from. The record is read every time it matters.

use geekofio_gateway::{Engine, EngineError, PolicyFiles};
use geekofio_store::charter::{self, RecordId};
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

    /// The record that lets these policies decide, or why none does.
    pub(crate) async fn in_force(&self, executor: impl PgExecutor<'_>) -> Result<RecordId, String> {
        self.matching(executor)
            .await
            .map_err(|unmatched| unmatched.why)
    }

    /// [`Policies::in_force`], saying whether the record was read and trusted.
    pub(crate) async fn matching(
        &self,
        executor: impl PgExecutor<'_>,
    ) -> Result<RecordId, Unmatched> {
        let unmatched = |why| Unmatched { why, unread: false };
        match charter::latest(executor).await {
            Ok(Some((record, release))) if release.policies == self.sha256 => Ok(record),
            Ok(Some((_, release))) => Err(unmatched(format!(
                "the record names policy files {}, this gateway has {}",
                hex(&release.policies),
                hex(&self.sha256)
            ))),
            Ok(None) => Err(unmatched("none is recorded".to_owned())),
            Err(error) => Err(Unmatched {
                why: format!("the record could not be read: {error}"),
                unread: true,
            }),
        }
    }
}

/// Why no record lets the policies decide.
pub(crate) struct Unmatched {
    pub(crate) why: String,
    /// The record could not be read and trusted.
    pub(crate) unread: bool,
}
