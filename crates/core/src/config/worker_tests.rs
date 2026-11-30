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

/// What the config load runs, as `(path, code)` pairs: the loader, the
/// config module, the defaults merge, `cargo metadata` read and `${VAR}`
/// expansion it calls, and every core module those sources name (`crate::x`
/// in core, `anodizer_core::x` anywhere), followed until no new module is
/// named. A module that defines one of `readers` (the thread state's own
/// home) is read only for the bodies of the functions the load names in it
/// by path (`crate::run::fixed_limit(`), since its other functions are not
/// run by the load.
fn config_load_code(readers: &regex::Regex) -> Vec<(String, String)> {
    use crate::test_helpers::test_sources::{ProductionSource, function_bodies};
    let named = cached_regex(
        r"\b(?:crate|anodizer_core)::([a-z_][a-z0-9_]*)((?:::[A-Za-z_][A-Za-z0-9_]*)*)\(",
    );
    let path_of = |source: &ProductionSource| source.path.to_string_lossy().replace('\\', "/");
    let module_of = |path: &str| -> Option<String> {
        let rest = &path[path.find("crates/core/src/")? + "crates/core/src/".len()..];
        Some(rest.split('/').next()?.trim_end_matches(".rs").to_string())
    };
    let is_loader = |path: &str| path.ends_with("crates/cli/src/pipeline/config_loader.rs");
    let owners: std::collections::BTreeSet<String> = production_corpus()
        .iter()
        .filter(|source| {
            source.bodies.iter().any(|body| {
                body.lines()
                    .next()
                    .is_some_and(|head| head.contains("fn ") && readers.is_match(head))
            })
        })
        .filter_map(|source| module_of(&path_of(source)))
        .collect();
    let mut modules: std::collections::BTreeSet<String> =
        ["config", "defaults_merge", "cargo_lock", "env_expand"]
            .into_iter()
            .map(str::to_string)
            .collect();
    let mut called: std::collections::BTreeSet<(String, String)> = Default::default();
    loop {
        let before = (modules.len(), called.len());
        for source in production_corpus() {
            let path = path_of(source);
            let whole = is_loader(&path)
                || module_of(&path).is_some_and(|m| modules.contains(&m) && !owners.contains(&m));
            if !whole {
                continue;
            }
            let core = path.contains("crates/core/src/");
            for m in named.captures_iter(&without_comments(&source.text)) {
                if !(core || m[0].starts_with("anodizer_core")) || &m[1] == "test_helpers" {
                    continue;
                }
                if owners.contains(&m[1]) {
                    let function = m[2].rsplit("::").next().unwrap_or_default();
                    called.insert((m[1].to_string(), function.to_string()));
                } else {
                    modules.insert(m[1].to_string());
                }
            }
        }
        if (modules.len(), called.len()) == before {
            break;
        }
    }
    let mut code = Vec::new();
    for source in production_corpus() {
        let path = path_of(source);
        let module = module_of(&path);
        if is_loader(&path)
            || module
                .as_ref()
                .is_some_and(|m| modules.contains(m) && !owners.contains(m))
        {
            code.push((path, without_comments(&source.text)));
        } else if let Some(module) = module.filter(|m| owners.contains(m)) {
            for body in function_bodies(&without_comments(&source.text)) {
                let head = body.lines().next().unwrap_or_default();
                if called.iter().any(|(owner, function)| {
                    *owner == module
                        && head.contains(&format!("fn {function}"))
                        && !head.contains(&format!("fn {function}_"))
                }) {
                    code.push((
                        path.clone(),
                        body.lines().skip(1).collect::<Vec<_>>().join("\n"),
                    ));
                }
            }
        }
    }
    code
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
    let code = config_load_code(readers);
    for module in ["http", "log", "path_util", "error_class", "run", "retry"] {
        assert!(
            code.iter()
                .any(|(path, _)| path.contains(&format!("crates/core/src/{module}"))),
            "the load calls into {module}, so the scan reads it"
        );
    }
    for (path, code) in code {
        read += 1;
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
