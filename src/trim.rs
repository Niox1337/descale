//! The `descale trim` command.

use crate::context::{Context, Outcome};
use crate::error::Error;

pub fn run(_ctx: &Context, dry_run: bool, fix: bool) -> Result<Outcome, Error> {
    Err(Error::NotImplemented("trim"))
}
