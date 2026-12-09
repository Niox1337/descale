//! The `descale cache why` command.

use crate::context::{Context, Outcome};
use crate::error::Error;

pub fn run(_ctx: &Context, package: Option<&str>) -> Result<Outcome, Error> {
    Err(Error::NotImplemented("cache why"))
}
