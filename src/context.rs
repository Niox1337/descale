//! State shared by every command.
//!
//! Commands print human readable text by default. With `--json` they print one JSON document
//! on standard output instead and keep standard output free of anything else. JSON documents
//! are objects with `"command"` and `"schema": 1` members, sizes are integers in bytes and
//! paths are strings. Diagnostics always go to standard error.
//!
//! A command that finds something worth acting on returns [`Outcome::Findings`]. The process
//! exits with status 2 for that outcome when `--strict` is given and with status 0 otherwise.
//! Status 1 is reserved for errors.

use std::path::PathBuf;

/// Options that apply to every command.
#[derive(Debug, Clone)]
pub struct Context {
    /// Directory the command was started in.
    pub dir: PathBuf,
    /// Print a JSON document instead of text.
    pub json: bool,
}

/// Result of a command that completed without error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing needs attention.
    Clean,
    /// The command found something a CI job should fail on.
    Findings,
}
