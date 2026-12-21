//! Python linting, formatting, and static analysis for `omni` (forked `ruff`).

pub use ruff::{ExitStatus, args, run};
pub use ruff_command_line::expand_args;
