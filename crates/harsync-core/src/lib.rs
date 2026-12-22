//! Core library for `harsync`: desired-state configuration, unified harness
//! metadata, planning, validation and synchronization.
//!
//! The command-line crate only handles presentation; everything that parses
//! configuration, models harnesses or touches native files lives here.

#![deny(clippy::print_stdout, clippy::print_stderr)]

pub mod bundles;
pub mod config;
pub mod doctor;
pub mod engine;
pub mod files;
pub mod harnesses;
pub mod instructions;
pub mod lockfile;
pub mod mcp;
pub mod paths;
pub mod resolve;
pub mod skills;
pub mod state;

pub use config::Config;
pub use harnesses::HarnessSpec;
pub use paths::Env;
pub use resolve::{EnvNotice, Resolution, ResolvedTarget, resolve_targets};
pub use state::{State, StateStore};

/// Stable machine-readable error codes for agents and scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Code {
    /// The configuration file failed to load or validate.
    ConfigInvalid,
    /// A native file or entry conflicts with the desired state.
    Conflict,
    /// Another `harsync` process holds the state lock.
    Locked,
    /// The underlying state or native file changed since preview.
    RevisionMismatch,
    /// A referenced harness or account target is unknown.
    HarnessNotFound,
    /// Two targets resolve to the same destination path through environment overrides.
    EnvOverlap,
    /// A command is scaffolded but not implemented yet.
    Unimplemented,
    /// Any other error; the message describes the failure.
    Other,
}

impl Code {
    /// The code string emitted in `harsync-error` JSON output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConfigInvalid => "config_invalid",
            Self::Conflict => "conflict",
            Self::Locked => "locked",
            Self::RevisionMismatch => "revision_mismatch",
            Self::HarnessNotFound => "harness_not_found",
            Self::EnvOverlap => "env_overlap",
            Self::Unimplemented => "unimplemented",
            Self::Other => "other",
        }
    }
}

/// An error carrying a machine-readable [`Code`] and structured details.
#[derive(Debug)]
pub struct Coded {
    code: Code,
    message: String,
    details: serde_json::Map<String, serde_json::Value>,
    source: Option<anyhow::Error>,
}

impl Coded {
    /// Creates a new coded error with a message.
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: serde_json::Map::new(),
            source: None,
        }
    }

    /// Creates a coded error wrapping an underlying cause.
    pub fn wrap(code: Code, message: impl Into<String>, source: anyhow::Error) -> Self {
        Self {
            source: Some(source),
            ..Self::new(code, message)
        }
    }

    /// Attaches a structured key-value field to the error details.
    pub fn with(mut self, key: &str, value: impl Into<serde_json::Value>) -> Self {
        self.details.insert(key.to_string(), value.into());
        self
    }

    /// Returns the error's machine-readable code.
    pub fn code(&self) -> Code {
        self.code
    }

    /// Returns the structured detail map.
    pub fn details(&self) -> &serde_json::Map<String, serde_json::Value> {
        &self.details
    }
}

impl std::fmt::Display for Coded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Coded {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|e| e.as_ref() as _)
    }
}

/// Extracts the first [`Coded`] error from an `anyhow::Error` chain, falling
/// back to [`Code::Other`] with no details.
pub fn classify(error: &anyhow::Error) -> (Code, serde_json::Map<String, serde_json::Value>) {
    for cause in error.chain() {
        if let Some(coded) = cause.downcast_ref::<Coded>() {
            return (coded.code, coded.details.clone());
        }
    }
    (Code::Other, serde_json::Map::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_coded_errors_through_anyhow_context() {
        let err = anyhow::Error::new(
            Coded::new(Code::ConfigInvalid, "invalid target").with("target", "bogus"),
        )
        .context("loading config");

        let (code, details) = classify(&err);
        assert_eq!(code, Code::ConfigInvalid);
        assert_eq!(details["target"], "bogus");
        assert_eq!(code.as_str(), "config_invalid");
        assert_eq!(classify(&anyhow::anyhow!("plain")).0, Code::Other);
    }
}
