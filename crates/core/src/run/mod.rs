//! Single subprocess-execution helper that captures stdout/stderr and routes
//! the result through `StageLogger::check_output`.
//!
//! Consolidates the spawn / capture / report-on-failure pattern that every
//! stage repeats by hand so the success/failure output stays consistent.
//! Every helper runs the child through the same capture loop; verbosity only
//! decides whether the captured lines are also printed as they arrive:
//!
//! - **Default (quiet) verbosity** — the child's output is captured silently;
//!   on success nothing prints, on non-zero exit the logger emits the redacted
//!   stderr/stdout and `bail!`s with a tail-truncated, redacted stderr tail
//!   embedded in the error chain.
//! - **Verbose / debug** — the child's stdout and stderr are *teed* live to
//!   this process's **stderr** (after secret redaction) AND captured into
//!   in-memory buffers, so a long-running tool (cargo, snapcraft, nix-build,
//!   upx) shows progress as it runs while the failure path keeps the full
//!   captured output for the error embed. The tee deliberately goes to stderr,
//!   never stdout — anodizer's stdout is a machine-readable data channel (GHA
//!   step outputs, JSON payloads) that a teed child stream would corrupt.
//!
//! - **After the child exits** — reading stdout and stderr, and writing any
//!   stdin payload, stop once the pipes close, or `POST_EXIT_DRAIN_WINDOW`
//!   after the child exited, whichever comes first. A process the child
//!   started that still holds its stdin, stdout or stderr (`tool &`, a daemon
//!   it launched) therefore cannot keep the call waiting: the helper returns
//!   the child's own exit status with the output read so far and prints
//!   `stopped using the pipes of <label> 5s after it exited: a process it
//!   started still holds them` at verbose. The threads that were using the
//!   pipes close them within `PIPE_POLL_INTERVAL` after that. The exception is
//!   the stdin writer on Windows, which can only check between `STDIN_CHUNK`
//!   writes: a write the leftover process never reads keeps that thread and
//!   the pipe until the process reads or exits.
//!   The window applies to every `run_*` helper, with or without a timeout,
//!   on every platform; a timeout-bounded helper additionally kills the
//!   leftover process tree after its own shorter grace.
//!
//! This module does **not** construct a [`std::process::Command`] — that would
//! make `core` a subprocess-spawn site, which the module-boundary rule
//! forbids. It runs an already-built command supplied by the caller (`&mut
//! Command`), which `module-boundaries.md` explicitly sanctions.
//!
//! Submodules:
//! - `exec` — the `run_checked*` / `run_capture*` entry points and the
//!   spawn / tee / bounded-wait capture loop behind them.
//! - `fixed_limit` — the fixed limits of the network-bound spawns, which a
//!   test can shorten on its own thread.
//! - `pipe` — the readiness waits that let an abandoned reader or stdin writer
//!   close its pipe promptly.
//! - `process_tree` — child-subtree isolation and reaping (Unix process
//!   group, Windows Job Object), the live-subtree registry, and the external
//!   SIGTERM/SIGINT handler that empties it.
//! - `untimed` — the spawn path of every other production command
//!   ([`RecordedCommand`]) and the record of each child run with no timeout.

mod exec;
mod fixed_limit;
mod pipe;
mod process_tree;
pub(crate) use process_tree::holding_the_spawn_gate;
#[cfg(test)]
pub(crate) use process_tree::on_a_thread_holding_the_spawn_gate_for_good;
mod tool_limit;
mod untimed;

#[cfg(test)]
mod tests;

pub use exec::{
    run_capture, run_capture_timeout, run_capture_timeout_leaving_daemons, run_checked,
    run_checked_timeout, run_checked_with_stdin, run_checked_with_stdin_timeout,
};
pub use fixed_limit::fixed_limit;
#[cfg(any(test, feature = "test-helpers"))]
pub(crate) use fixed_limit::shortened_fixed_limit;
#[cfg(any(test, feature = "test-helpers"))]
pub use fixed_limit::{FixedLimitOverride, shorten_fixed_limits};
pub use process_tree::{
    end_children_and_restore_console, exit_ending_children, install_termination_handler,
};
pub use tool_limit::{CI_PROMPT_NOTE, ToolLimit, ToolTimedOut, is_tool_timeout};
pub use untimed::{
    RecordedChild, RecordedCommand, ending_tool_output, ending_tool_output_with_input,
    ending_tool_within,
};
