use std::time::Duration;

use super::on_config_worker;
use crate::test_helpers::test_sources::{cached_regex, production_corpus, without_comments};
use crate::test_helpers::tracing_capture::capture_tracing_warnings;

#[test]
#[serial_test::serial(tracing)]
fn the_config_worker_carries_the_callers_thread_state() {
    let _scope = crate::retry::RetryScope::enter("caller-scope");
    let _short = crate::run::shorten_fixed_limits(Duration::from_millis(7));
    let mut seen = None;
    let captured = capture_tracing_warnings(|| {
        let span = tracing::warn_span!("caller_span");
        let _in = span.enter();
        seen = Some(
            on_config_worker(|| {
                tracing::warn!("a warning from the load");
                Ok((
                    crate::retry::current_scope(),
                    crate::run::fixed_limit(Duration::from_secs(60)),
                    std::thread::current().name().map(str::to_string),
                ))
            })
            .expect("the worker runs"),
        );
    });
    let (scope, limit, thread) = seen.expect("the closure ran");
    assert_eq!(thread.as_deref(), Some("anodizer-config-load"));
    assert_eq!(scope.as_deref(), Some("caller-scope"));
    assert_eq!(limit, Duration::from_millis(7));
    assert!(
        captured.contains("caller_span") && captured.contains("a warning from the load"),
        "the load's warning reaches the caller's subscriber under its span: {captured:?}"
    );
}

/// The production sources of the config load: the loader, the config
/// module, and the defaults merge, `cargo metadata` read and `${VAR}`
/// expansion it calls.
fn is_config_load_source(path: &str) -> bool {
    path.ends_with("crates/cli/src/pipeline/config_loader.rs")
        || path.contains("crates/core/src/config/")
        || path.ends_with("crates/core/src/defaults_merge.rs")
        || path.ends_with("crates/core/src/cargo_lock.rs")
        || path.ends_with("crates/core/src/env_expand.rs")
}

#[test]
fn the_config_load_reads_no_thread_state_the_worker_leaves_behind() {
    // The readers of the thread-local state `on_config_worker` does not
    // forward: the writeback guard's journal, the publisher budget anchor,
    // the spawn gate taken for good at exit, and the `tag` command's state.
    let readers = cached_regex(
        r"(^|[^A-Za-z0-9_])(record_before_write|write_recorded|write_recorded_with|record_written|tree_guard::planning|current_budget_anchor|retry_deadline|end_children_and_restore_console|exit_ending_children|hold_the_spawn_gate_for_good)\(|commands::tag::",
    );
    let mut read = 0usize;
    let mut found = Vec::new();
    for source in production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        if !is_config_load_source(&path) {
            continue;
        }
        read += 1;
        let code = without_comments(&source.text);
        for m in readers.find_iter(&code) {
            found.push(format!("{path}: {}", m.as_str().trim()));
        }
    }
    assert!(
        found.is_empty(),
        "the config load reads thread-local state its worker does not inherit; \
         forward it in on_config_worker: {found:#?}"
    );
    assert!(
        read >= 20,
        "the scan reads the config load's sources, found {read}"
    );
}

/// The full `Config` deserializations in a body read with its whitespace
/// removed.
fn config_deserializations(squeezed: &str) -> usize {
    cached_regex(
        r"(from_str|from_value|from_slice|from_reader|deserialize)::<(_,)?((crate|anodizer_core|super)::(config::)?)?Config>",
    )
    .find_iter(squeezed)
    .count()
        + cached_regex(
            r"[A-Za-z0-9_)]:((crate|anodizer_core)::config::)?Config=(serde_yaml_ng|toml|serde_json|serde_path_to_error)::",
        )
        .find_iter(squeezed)
        .count()
}

fn deserializes_a_config(squeezed: &str) -> bool {
    config_deserializations(squeezed) > 0
}

fn squeeze(body: &str) -> String {
    without_comments(body).split_whitespace().collect()
}

fn fn_name(body: &str) -> Option<String> {
    let first = body.lines().next()?;
    cached_regex(r"\bfn\s+([A-Za-z0-9_]+)")
        .captures(first)
        .map(|c| c[1].to_string())
}

#[test]
fn every_full_config_deserialization_runs_on_the_config_worker() {
    for spelling in [
        "serde_yaml_ng::from_str::<Config>(block)",
        "serde_path_to_error::deserialize::<_, Config>(merged)",
        "toml::from_str::<anodizer_core::config::Config>(s)",
        "let config: Config = serde_yaml_ng::from_str(yaml)",
        "let mut c: crate::config::Config = serde_json::from_value(v)",
    ] {
        assert!(
            deserializes_a_config(&squeeze(spelling)),
            "the matcher reads {spelling}"
        );
    }
    assert!(!deserializes_a_config(&squeeze(
        "serde_yaml_ng::from_str::<WorkspaceConfig>(s)"
    )));

    // A body deserializing a `Config` either hands it to the worker itself
    // or is a function every caller of which runs on the worker.
    let bodies: Vec<(String, String, String)> = production_corpus()
        .iter()
        .flat_map(|source| {
            let path = source.path.to_string_lossy().replace('\\', "/");
            source.bodies.iter().map(move |body| {
                (
                    path.clone(),
                    fn_name(body).unwrap_or_default(),
                    squeeze(body),
                )
            })
        })
        .collect();
    let on_worker = |squeezed: &str| squeezed.contains("on_config_worker(");
    let mut sites = 0usize;
    let mut off_worker = Vec::new();
    for (path, name, squeezed) in &bodies {
        let here = config_deserializations(squeezed);
        if here == 0 {
            continue;
        }
        sites += here;
        if on_worker(squeezed) {
            continue;
        }
        // Walk the callers within the file up to the worker; a chain with no
        // caller, or one caller off the worker, fails.
        let mut pending = vec![name.clone()];
        let mut seen = std::collections::BTreeSet::new();
        let mut reaches = !name.is_empty();
        while let Some(callee) = pending.pop() {
            if !seen.insert(callee.clone()) {
                continue;
            }
            let call = cached_regex(format!(r"(^|[^A-Za-z0-9_]){callee}\("));
            let callers: Vec<_> = bodies
                .iter()
                .filter(|(p, n, s)| p == path && *n != callee && call.is_match(s))
                .collect();
            if callers.is_empty() {
                reaches = false;
                break;
            }
            for (_, caller, squeezed) in callers {
                if !on_worker(squeezed) {
                    pending.push(caller.clone());
                }
            }
        }
        if !reaches {
            off_worker.push(format!("{path}: fn {name}"));
        }
    }
    assert!(
        off_worker.is_empty(),
        "a full Config deserialization off the config worker; run it through \
         anodizer_core::config::on_config_worker: {off_worker:#?}"
    );
    assert!(
        sites >= 4,
        "the scan reads every full Config deserialization, found {sites}"
    );
}
