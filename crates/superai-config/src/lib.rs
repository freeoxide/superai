//! Layer 1: harness config files. Every operation reads fresh, backs up,
//! and writes back preserving keys superai does not model.

/// Atomic commit utilities.
pub mod atomic;
/// Backup catalog and verification.
pub mod backup;
/// Document envelope and selectors.
pub mod document;
/// Env file configs, comments and duplicate handling preserved.
pub mod env_file;
mod error;
/// Operation executor enforcing DOC-02 policies through the codecs.
pub mod executor;
/// Failure-injection surface for the mutation family (QAL-06).
pub mod injector;
/// Operation journal and startup crash recovery (MUT-09).
pub mod journal;
/// Strict JSON configs, key order preserved.
pub mod json;
/// JSONC configs (comments + trailing commas); lossy changing writes refused.
pub mod jsonc;
/// Unix mode audits for secret-bearing files and directories superai writes into.
pub mod permissions;
/// Recoverable quarantine for directory removal.
pub mod quarantine;
/// Raw editor backend: read/validate/diff/commit.
pub mod raw_editor;
mod safe_paths;
/// Filesystem snapshot and conflict token.
pub mod snapshot;
/// Managed-span codec for text fragments (DOC-08).
pub mod span_codec;
/// TOML configs, comments and formatting preserved.
pub mod toml_file;
/// Multi-file compensated transaction.
pub mod transaction;
/// YAML configs; reads/validate, lossy changing writes refused.
pub mod yaml;

#[cfg(test)]
mod test_util;

#[cfg(test)]
mod property_tests;

#[cfg(test)]
mod fuzz;

// Dev-dep of the bench target only; mark it used for the test build so
// `unused_crate_dependencies` stays quiet without an allow.
#[cfg(test)]
use criterion as _;

pub use error::{ConfigError, Result};
