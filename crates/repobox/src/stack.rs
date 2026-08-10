use std::path::Path;

use repobox_core::{ErrorKind, RepoboxError, Result};

use crate::cli::{Cli, StackCommand};
use crate::output::Output;

/// Dispatch a `repobox stack` subcommand.
///
/// This is the seam that the sandboxed-stacks rollout fills in: P1A-6 adds mode
/// normalization and workspace loading, and the P1B packages add the binding
/// resolver, guards, and preprod materialization. Until then every verb returns
/// a stable `stack_not_implemented` runtime error so agents get a predictable
/// contract instead of a panic.
// The `async` signature is the seam P1A-6 and P1B fill with awaited work.
#[allow(clippy::unused_async)]
pub async fn dispatch(
    _cli: &Cli,
    _output: &Output,
    _repository: &Path,
    command: StackCommand,
) -> Result<()> {
    let verb = match command {
        StackCommand::Up(_) => "up",
        StackCommand::Down(_) => "down",
        StackCommand::Status(_) => "status",
        StackCommand::Url(_) => "url",
        StackCommand::Exec(_) => "exec",
        StackCommand::List(_) => "list",
        StackCommand::Prune(_) => "prune",
        StackCommand::Logs(_) => "logs",
        StackCommand::Restart(_) => "restart",
    };
    Err(RepoboxError::new(
        ErrorKind::Runtime,
        "stack_not_implemented",
        format!("`repobox stack {verb}` is not implemented yet"),
    )
    .with_suggestion(
        "Track the sandboxed-stacks rollout; `repobox stack` lands across the P1A-6 and P1B packages.",
    ))
}
