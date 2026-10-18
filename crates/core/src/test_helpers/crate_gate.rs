//! Assertions for a crate a stage's gate turned off
//! ([`crate::entry_gate::report_crate_gate`]).

use crate::context::Context;
use crate::log::{LogCapture, LogLevel};

/// Assert that `line` is printed exactly once at the default level and that
/// the run's Summary records `<summary_label> — <reason>` under `stage`,
/// where `<reason>` is the text after `line`'s ` — `.
pub fn assert_crate_gate_reported(
    ctx: &Context,
    cap: &LogCapture,
    stage: &str,
    line: &str,
    summary_label: &str,
) {
    let printed: Vec<String> = cap
        .printed_messages(LogLevel::Status)
        .into_iter()
        .filter(|m| m == line)
        .collect();
    assert_eq!(
        printed.len(),
        1,
        "`{line}` must be printed once; printed: {:#?}",
        cap.all_messages()
    );
    let reason = line.split_once(" — ").map(|(_, r)| r).unwrap_or_default();
    let summary: Vec<String> = ctx
        .skip_memento
        .snapshot()
        .into_iter()
        .filter(|e| e.stage == stage)
        .map(|e| format!("{} — {}", e.label, e.reason))
        .collect();
    assert_eq!(
        summary,
        vec![format!("{summary_label} — {reason}")],
        "{stage}"
    );
}
