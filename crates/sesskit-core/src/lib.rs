//! Pure-Rust core library for SessKit.
//!
//! Owns normalized envelopes, time bounds, safe atomic output, windowed stats
//! aggregation, runtime/command descriptors, and (across subsequent milestones)
//! all seven runtime parsers and CLI command engines.

pub mod activity;
pub mod commands;
pub mod describe;
pub mod envelope;
mod liveness;
pub mod models;
pub mod parsers;
pub mod paths;
pub mod performance;
pub mod relations;
pub mod skills;
pub mod stats;
pub mod stream;
pub mod timeutil;
pub mod transcript;
pub mod upgrade;
pub mod usage;
pub mod verify;

pub use envelope::{
    err, ok, render_json, write_json, ApiError, Envelope, ErrorBody, Meta, API_VERSION,
    EXIT_AMBIGUOUS, EXIT_ERROR, EXIT_NOT_FOUND, EXIT_OK, EXIT_USAGE, TOOL_VERSION,
};
pub use sesskit_stats;
