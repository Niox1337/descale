//! Errors reported by descale commands.

use std::fmt;
use std::io;

#[derive(Debug)]
pub enum Error {
    /// A git command failed, usually because the directory is not inside a repository.
    Git(String),
    /// A seed request that cannot be carried out.
    Seed(String),
    /// A sweep request that cannot be carried out.
    Sweep(String),
    /// Cargo could not describe the workspace.
    Cargo(String),
    /// A `descale trim` request that cannot be carried out.
    Trim(String),
    /// A `descale deps` request that cannot be carried out.
    Deps(String),
    /// The compiler could not be run, for example because the pinned toolchain is not installed.
    Rustc(String),
    /// A `descale report` that could not measure anything.
    Report(String),
    /// An operating system call failed.
    Io { context: String, source: io::Error },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Git(message) => write!(f, "git failed: {message}"),
            Self::Seed(message)
            | Self::Sweep(message)
            | Self::Trim(message)
            | Self::Deps(message)
            | Self::Report(message) => f.write_str(message),
            Self::Cargo(message) => write!(f, "cargo failed: {message}"),
            Self::Rustc(message) => write!(f, "rustc failed: {message}"),
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
