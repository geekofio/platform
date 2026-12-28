use std::fmt;

use cedar_policy::{
    CedarSchemaError, ParseErrors, SchemaWarning, ValidationError, ValidationWarning,
};

/// Which of the engine's two policy sets something refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicySetName {
    Permitted,
    Autonomous,
}

impl fmt::Display for PolicySetName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Permitted => "permitted",
            Self::Autonomous => "autonomous",
        })
    }
}

/// Why an engine could not be constructed.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("the schema does not parse: {0}")]
    Schema(#[source] Box<CedarSchemaError>),
    #[error("the schema has warnings: {warnings:?}")]
    SchemaWarnings { warnings: Vec<SchemaWarning> },
    #[error("the {set} policy set does not parse: {source}")]
    Parse {
        set: PolicySetName,
        source: Box<ParseErrors>,
    },
    #[error("the {set} policy set does not match the schema: {errors:?}")]
    Validation {
        set: PolicySetName,
        errors: Vec<ValidationError>,
    },
    // A policy that can never apply only warns, so a forbid like that does nothing.
    #[error("the {set} policy set has validation warnings: {warnings:?}")]
    Warnings {
        set: PolicySetName,
        warnings: Vec<ValidationWarning>,
    },
    // An unlinked template never applies, so a forbid written as one does nothing.
    #[error("the {set} policy set contains a template")]
    Template { set: PolicySetName },
}
