//! The `descale cache sweep` command.

use crate::context::{Context, Outcome};
use crate::error::Error;

pub fn run(_ctx: &Context, dry_run: bool, yes: bool, max_age: u64) -> Result<Outcome, Error> {
    Err(Error::NotImplemented("cache sweep"))
}
