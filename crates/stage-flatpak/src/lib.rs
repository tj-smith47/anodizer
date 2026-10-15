#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

mod helpers;
mod manifest;
mod stage;

pub(crate) use helpers::*;
pub(crate) use manifest::*;
pub use stage::*;

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests;
