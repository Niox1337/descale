//! The `descale deps` command.

use crate::context::{Context, Outcome};
use crate::error::Error;

pub fn run(_ctx: &Context) -> Result<Outcome, Error> {
    Err(Error::NotImplemented("deps"))
}
