//! Errors reported by descale commands.

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// The requested command exists in the interface but has no implementation.
    NotImplemented(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotImplemented(command) => {
                write!(f, "`descale {command}` is not implemented yet")
            }
        }
    }
}

impl std::error::Error for Error {}
