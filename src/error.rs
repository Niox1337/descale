//! Errors reported by descale commands.

use std::fmt;
use std::io;

#[derive(Debug)]
pub enum Error {
    /// The requested command exists in the interface but has no implementation.
    NotImplemented(&'static str),
    /// A git command failed, usually because the directory is not inside a repository.
    Git(String),
    /// A seed request that cannot be carried out.
    Seed(String),
    /// A sweep request that cannot be carried out.
    Sweep(String),
    /// Cargo could not describe the workspace.
    Cargo(String),
    /// An operating system call failed.
    Io { context: String, source: io::Error },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotImplemented(command) => {
                write!(f, "`descale {command}` is not implemented yet")
            }
            Self::Git(message) => write!(f, "git failed: {message}"),
            Self::Seed(message) | Self::Sweep(message) => f.write_str(message),
            Self::Cargo(message) => write!(f, "cargo failed: {message}"),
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
