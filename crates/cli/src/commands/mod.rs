/// Return a refusal of `tag` or `bump` that stops the run before anything
/// is written: a message classed deterministic, so the run exits 2
/// (`anodizer_core::error_class::EXIT_DETERMINISTIC`), as every other
/// pre-write refusal of the version writeback does.
macro_rules! refuse {
    ($($arg:tt)*) => {
        return Err(refusal!($($arg)*))
    };
}

/// The error `refuse!` returns, for a caller that builds it (an
/// `ok_or_else`, a `map_err`).
macro_rules! refusal {
    ($($arg:tt)*) => {
        anodizer_core::error_class::deterministic_msg(format!($($arg)*))
    };
}

pub mod announce_cmd;
pub mod build;
pub mod bump;
pub mod changelog;
pub mod changelog_sync;
pub mod check;
pub mod completion;
pub mod continue_cmd;
pub mod healthcheck;
pub mod helpers;
pub mod init;
pub mod jsonschema;
pub mod notify;
pub mod preflight;
pub mod promote;
pub mod publish_cmd;
pub mod publisher;
pub mod release;
pub mod resolve_tag;
pub mod tag;
pub mod targets;
pub mod tools;
pub mod version_files_resolve;
pub mod vocabulary;
