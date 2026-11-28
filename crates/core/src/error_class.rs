//! Deterministic-error classification for the CLI exit contract.
//!
//! Retry wrappers around anodizer (CI actions, shell loops) need to tell a
//! transient failure (network flake, registry 5xx — worth retrying) from a
//! deterministic one (unparseable config, invalid flag values, the
//! dist-not-empty guard — retrying burns attempts on an identical failure).
//! Two signals carry that classification:
//!
//! * **exit code [`EXIT_DETERMINISTIC`] (2)** — the Unix usage-error
//!   convention; everything else keeps exit 1.
//! * **stderr marker [`CLASS_MARKER`]** — a machine-readable line for
//!   wrappers that cannot rely on the exit code (or pin an older anodizer
//!   whose deterministic paths still exited 1).
//!
//! Classification is a conservative allowlist: an error is deterministic
//! only if its construction site wrapped it via [`deterministic`] /
//! [`deterministic_msg`]. Anything unwrapped — however config-shaped its
//! message looks — stays exit 1, so a transient failure can never be
//! misfiled as unretryable.

use std::fmt;

/// Exit code of a command that finished.
pub const EXIT_SUCCESS: i32 = 0;

/// Exit code of a failure that is not classed deterministic: running again
/// may succeed.
pub const EXIT_FAILURE: i32 = 1;

/// Exit code for deterministic config/usage errors (Unix usage-error
/// convention, and the code clap already uses for flag-parse errors).
pub const EXIT_DETERMINISTIC: i32 = 2;

/// Exit code of a panic, as Rust's own main thread exits on one.
pub const EXIT_PANIC: i32 = 101;

/// Exit code of a run ended at its `--timeout` (GNU `timeout` convention).
pub const EXIT_TIMED_OUT: i32 = 124;

/// Every exit code the binary ends with, and what it means; the exit-code
/// table of the CLI reference is generated from it.
pub const EXIT_CODES: &[(i32, &str)] = &[
    (
        EXIT_SUCCESS,
        "the command finished; `--help`, `--version` and a run with no command (which prints the help) exit `0` too",
    ),
    (
        EXIT_FAILURE,
        "the command failed and running it again may succeed: a network or registry error, a tool that failed, a `cargo update` that failed after the version writeback wrote",
    ),
    (
        EXIT_DETERMINISTIC,
        "the command failed and running it again without a change fails the same way: invalid config, flags or input, or a refusal made before anything was written; stderr ends with the line `anodizer-error-class: deterministic`. A flag clap cannot parse exits `2` with the same line",
    ),
    (
        EXIT_PANIC,
        "anodizer panicked, which is a bug; the panic message is on stderr",
    ),
    (
        EXIT_TIMED_OUT,
        "the run reached its `--timeout`; every process it started was ended first",
    ),
];

/// Machine-readable stderr marker emitted alongside every deterministic
/// error, mirroring the `anodizer-output <key>=<value>` payload convention.
pub const CLASS_MARKER: &str = "anodizer-error-class: deterministic";

/// Transparent marker wrapper: its presence anywhere in an `anyhow` chain
/// classifies the whole error as deterministic. Display and `source()`
/// forward to the wrapped error, so rendered output (top message + `caused
/// by:` chain) is byte-identical to the unwrapped error.
#[derive(Debug)]
pub struct DeterministicError(anyhow::Error);

impl fmt::Display for DeterministicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for DeterministicError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // Deref to the wrapped error's top and continue ITS chain — the
        // wrapper's own Display already carries the top message, so
        // returning the top itself would print it twice.
        self.0.source()
    }
}

/// Mark an error as deterministic. The returned error renders identically;
/// only [`is_deterministic`] can tell the difference.
pub fn deterministic(err: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(DeterministicError(err))
}

/// [`deterministic`] for message-shaped errors — the `Result<_, String>`
/// validator idiom (`.map_err(deterministic_msg)?`).
pub fn deterministic_msg<M>(msg: M) -> anyhow::Error
where
    M: fmt::Display + fmt::Debug + Send + Sync + 'static,
{
    deterministic(anyhow::Error::msg(msg))
}

/// True when any link of the chain is a [`DeterministicError`] marker —
/// context layered on top of a marked error does not hide it.
pub fn is_deterministic(err: &anyhow::Error) -> bool {
    err.chain().any(|c| c.is::<DeterministicError>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    /// The argument of every `exit_ending_children(` call in `text`, a
    /// trailing comma left out.
    fn exit_arguments(text: &str) -> Vec<String> {
        let call = crate::test_helpers::test_sources::cached_regex(
            r"\bexit_ending_children\s*\(".to_string(),
        );
        let mut found = Vec::new();
        for m in call.find_iter(text) {
            if text[..m.start()].trim_end().ends_with("fn") {
                continue;
            }
            let mut depth = 1usize;
            let rest = &text[m.end()..];
            let end = rest
                .char_indices()
                .find(|&(_, c)| {
                    match c {
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                    depth == 0
                })
                .map_or(rest.len(), |(i, _)| i);
            found.push(rest[..end].trim().trim_end_matches(',').trim().to_string());
        }
        found
    }

    /// The `EXIT_*` consts of this file, by name.
    fn exit_consts() -> std::collections::BTreeMap<String, i32> {
        crate::test_helpers::test_sources::cached_regex(
            r"pub const (EXIT_[A-Z_]+): i32 = (\d+);".to_string(),
        )
        .captures_iter(include_str!("error_class.rs"))
        .map(|c| (c[1].to_string(), c[2].parse().unwrap()))
        .collect()
    }

    /// Every exit code the binary ends with is a row of `EXIT_CODES`, which
    /// generates the exit-code table of the CLI reference: each production
    /// `exit_ending_children(` is handed one of this file's `EXIT_*` consts,
    /// and every const is a row.
    #[test]
    fn every_exit_the_binary_makes_is_a_row_of_the_exit_code_table() {
        use crate::test_helpers::test_sources::{production_corpus, without_comments};
        let consts = exit_consts();
        let rows: Vec<i32> = EXIT_CODES.iter().map(|(code, _)| *code).collect();
        let mut codes: Vec<i32> = consts.values().copied().collect();
        codes.sort_unstable();
        assert_eq!(
            rows, codes,
            "EXIT_CODES holds one row per EXIT_* const, in order"
        );
        let named = crate::test_helpers::test_sources::cached_regex(
            r"^(?:[A-Za-z_][A-Za-z0-9_]*\s*::\s*)*(EXIT_[A-Z_]+)$".to_string(),
        );
        let mut offenders = Vec::new();
        let mut calls = 0usize;
        for source in production_corpus() {
            let path = source.path.display().to_string().replace('\\', "/");
            for body in &source.bodies {
                for arg in exit_arguments(&without_comments(body)) {
                    calls += 1;
                    let known = named
                        .captures(&arg)
                        .is_some_and(|c| consts.contains_key(&c[1]));
                    if !known {
                        offenders.push(format!("{path}: exit_ending_children({arg})"));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "exit with an EXIT_* const of anodizer_core::error_class, adding a row to \
             EXIT_CODES for a new code: {offenders:#?}"
        );
        assert!(calls >= 10, "read {calls} exit calls");
    }

    #[test]
    fn an_exit_argument_is_read_whole_in_every_spelling() {
        let text = "fn exit_ending_children(code: i32) {} fn f() { exit_ending_children(1); \
                    run::exit_ending_children(\n    crate::error_class::EXIT_FAILURE,\n); \
                    exit_ending_children(code(2)); }";
        assert_eq!(
            exit_arguments(text),
            ["1", "crate::error_class::EXIT_FAILURE", "code(2)"]
        );
        assert_eq!(exit_consts().get("EXIT_TIMED_OUT"), Some(&124));
    }

    #[test]
    fn plain_error_is_not_deterministic() {
        let err = anyhow::anyhow!("network timeout");
        assert!(!is_deterministic(&err));
    }

    #[test]
    fn wrapped_error_is_deterministic() {
        let err = deterministic(anyhow::anyhow!("bad config"));
        assert!(is_deterministic(&err));
    }

    #[test]
    fn msg_wrapper_is_deterministic() {
        let err = deterministic_msg("unknown publisher 'nmp'".to_string());
        assert!(is_deterministic(&err));
    }

    #[test]
    fn context_on_top_still_detected() {
        let err: anyhow::Error = Err::<(), _>(deterministic_msg("parse failure"))
            .context("failed to load config")
            .unwrap_err();
        assert!(is_deterministic(&err));
    }

    #[test]
    fn display_and_chain_render_identically_to_unwrapped() {
        let unwrapped: anyhow::Error = Err::<(), _>(anyhow::anyhow!("root cause"))
            .context("middle")
            .context("top")
            .unwrap_err();
        let wrapped = deterministic(
            Err::<(), _>(anyhow::anyhow!("root cause"))
                .context("middle")
                .context("top")
                .unwrap_err(),
        );
        assert_eq!(wrapped.to_string(), unwrapped.to_string());
        let unwrapped_chain: Vec<String> = unwrapped.chain().map(|c| c.to_string()).collect();
        let wrapped_chain: Vec<String> = wrapped.chain().map(|c| c.to_string()).collect();
        assert_eq!(wrapped_chain, unwrapped_chain);
    }
}
