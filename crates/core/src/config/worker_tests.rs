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
/// named. A module is named by a call through its path (`crate::x::f(`) or
/// by a `use` of it or of one of its items (`use crate::x;`,
/// `use crate::x::{f, g as h};`, `use crate::{x::f, y};`). A module that
/// defines one of `readers` (the thread state's own home) is read only for
/// the bodies of the functions the load calls in it: by path
/// (`crate::run::fixed_limit(`), through a module import (`run::f(`) or by
/// the bare name an item import binds (`f(`), since its other functions are
/// not run by the load. A path through `super::` is read as the `crate::`
/// path it resolves to, a glob import (`use crate::x::*;`) binds every bare
/// call, an item import of a type or module is followed through its path
/// (`Limit::of(`, `exec::f(`), and a function passed by name
/// (`map(f)`, `map(crate::x::f)`) counts as called.
fn config_load_code(readers: &regex::Regex) -> Vec<(String, String)> {
    let sources: Vec<(String, String)> = production_corpus()
        .iter()
        .map(|source| {
            (
                source.path.to_string_lossy().replace('\\', "/"),
                source.text.clone(),
            )
        })
        .collect();
    config_load_code_in(&sources, readers)
}

/// The paths a `use` tree names after its `crate::` / `anodizer_core::`
/// root, each with the name it binds: `{x::f, y as z, w::{self as v}}`
/// gives `x::f` (`f`), `y` (`z`) and `w` (`v`).
fn use_tree_paths(tree: &str) -> Vec<(Vec<String>, String)> {
    fn parse(
        tokens: &[String],
        at: &mut usize,
        prefix: &[String],
        out: &mut Vec<(Vec<String>, String)>,
    ) {
        let mut path = prefix.to_vec();
        let mut bound = None;
        while let Some(token) = tokens.get(*at) {
            match token.as_str() {
                "{" => {
                    *at += 1;
                    while tokens.get(*at).is_some_and(|t| t != "}") {
                        parse(tokens, at, &path, out);
                        if tokens.get(*at).is_some_and(|t| t == ",") {
                            *at += 1;
                        }
                    }
                    *at += 1;
                    return;
                }
                "," | "}" => break,
                "::" => *at += 1,
                "as" => {
                    bound = tokens.get(*at + 1).cloned();
                    *at += 2;
                }
                word => {
                    path.push(word.to_string());
                    *at += 1;
                }
            }
        }
        if path.last().is_some_and(|last| last == "self") {
            path.pop();
        }
        if path.len() > prefix.len() || (bound.is_some() && !path.is_empty()) {
            let name = bound.unwrap_or_else(|| path.last().cloned().unwrap_or_default());
            out.push((path, name));
        }
    }
    let spaced = tree
        .replace("::", " :: ")
        .replace('{', " { ")
        .replace('}', " } ")
        .replace(',', " , ");
    let tokens: Vec<String> = spaced.split_whitespace().map(str::to_string).collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        parse(&tokens, &mut at, &[], &mut out);
        at += 1;
    }
    out
}

/// `code`, of the core source at `path`, with every `super::` path written
/// as the `crate::` path it names: `super::x` in `config/load.rs` is
/// `crate::config::x`, and in `config/mod.rs` `crate::x`.
fn resolve_super_paths(path: &str, code: &str) -> String {
    let Some(at) = path.find("crates/core/src/") else {
        return code.to_string();
    };
    let rest = path[at + "crates/core/src/".len()..].trim_end_matches(".rs");
    let mut module: Vec<&str> = rest.split('/').collect();
    if matches!(module.last(), Some(&"mod" | &"lib")) {
        module.pop();
    }
    cached_regex(r"\b((?:super\s*::\s*)+)")
        .replace_all(code, |c: &regex::Captures| {
            let ups = c[1].matches("super").count();
            let kept = module.len().saturating_sub(ups);
            let mut resolved = String::from("crate::");
            for segment in &module[..kept] {
                resolved.push_str(segment);
                resolved.push_str("::");
            }
            resolved
        })
        .into_owned()
}

/// [`config_load_code`] over `sources`, given as `(path, production text)`.
fn config_load_code_in(
    sources: &[(String, String)],
    readers: &regex::Regex,
) -> Vec<(String, String)> {
    use crate::test_helpers::test_sources::function_bodies;
    let named = cached_regex(
        r"\b(?:crate|anodizer_core)::([a-z_][a-z0-9_]*)((?:::[A-Za-z_][A-Za-z0-9_]*)*)\s*[(),]",
    );
    let imports = cached_regex(r"\buse\s+(crate|anodizer_core)\s*::\s*([^;]*);");
    let module_of = |path: &str| -> Option<String> {
        let rest = &path[path.find("crates/core/src/")? + "crates/core/src/".len()..];
        Some(rest.split('/').next()?.trim_end_matches(".rs").to_string())
    };
    let is_loader = |path: &str| path.ends_with("crates/cli/src/pipeline/config_loader.rs");
    let owners: std::collections::BTreeSet<String> = sources
        .iter()
        .filter(|(_, text)| {
            function_bodies(text).iter().any(|body| {
                body.lines()
                    .next()
                    .is_some_and(|head| head.contains("fn ") && readers.is_match(head))
            })
        })
        .filter_map(|(path, _)| module_of(path))
        .collect();
    let mut modules: std::collections::BTreeSet<String> =
        ["config", "defaults_merge", "cargo_lock", "env_expand"]
            .into_iter()
            .map(str::to_string)
            .collect();
    let mut called: std::collections::BTreeSet<(String, String)> = Default::default();
    loop {
        let before = (modules.len(), called.len());
        for (path, text) in sources {
            let whole = is_loader(path)
                || module_of(path).is_some_and(|m| modules.contains(&m) && !owners.contains(&m));
            if !whole {
                continue;
            }
            let core = path.contains("crates/core/src/");
            let code = without_comments(text);
            let code = if core {
                resolve_super_paths(path, &code)
            } else {
                code
            };
            let mut name = |module: &str, function: &str| {
                if module == "test_helpers" {
                } else if owners.contains(module) {
                    called.insert((module.to_string(), function.to_string()));
                } else {
                    modules.insert(module.to_string());
                }
            };
            for m in named.captures_iter(&code) {
                if core || m[0].starts_with("anodizer_core") {
                    name(&m[1], m[2].rsplit("::").next().unwrap_or_default());
                }
            }
            for m in imports.captures_iter(&code) {
                if !(core || &m[1] == "anodizer_core") {
                    continue;
                }
                for (item, bound) in use_tree_paths(&m[2]) {
                    let module = item[0].as_str();
                    if !owners.contains(module) {
                        name(module, "");
                        continue;
                    }
                    // A glob binds every name, so every bare call or name
                    // passed is read as one of the owner's functions.
                    let bound = if bound == "*" {
                        "[A-Za-z_][A-Za-z0-9_]*".to_string()
                    } else {
                        regex::escape(&bound)
                    };
                    let call = if item.len() == 1 {
                        format!(
                            r"(?:^|[^A-Za-z0-9_:.])(?:{bound})((?:::[A-Za-z_][A-Za-z0-9_]*)+)\s*[(),]"
                        )
                    } else {
                        format!(
                            r"(?:^|[^A-Za-z0-9_:.])({bound})((?:::[A-Za-z_][A-Za-z0-9_]*)*)\s*[(),]"
                        )
                    };
                    for c in cached_regex(&call).captures_iter(&code) {
                        let function = if item.len() == 1 {
                            c[1].rsplit("::").next().unwrap_or_default().to_string()
                        } else if !c[2].is_empty() {
                            c[2].rsplit("::").next().unwrap_or_default().to_string()
                        } else if item.last().is_some_and(|last| last == "*") {
                            c[1].to_string()
                        } else {
                            item.last().cloned().unwrap_or_default()
                        };
                        name(module, &function);
                    }
                }
            }
        }
        if (modules.len(), called.len()) == before {
            break;
        }
    }
    let mut code = Vec::new();
    for (path, text) in sources {
        let module = module_of(path);
        if is_loader(path)
            || module
                .as_ref()
                .is_some_and(|m| modules.contains(m) && !owners.contains(m))
        {
            code.push((path.clone(), without_comments(text)));
        } else if let Some(module) = module.filter(|m| owners.contains(m)) {
            for body in function_bodies(&without_comments(text)) {
                let head = body.lines().next().unwrap_or_default();
                if called.iter().any(|(owner, function)| {
                    *owner == module
                        && !function.is_empty()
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

/// The load's module walk follows every spelling that names a module or a
/// function of an owner module: a call by path, a module import and a call
/// through it, an item import (renamed or not) and a bare call, and a tree
/// under the crate root; an owner's function the load does not call, and a
/// module named nowhere, are not read.
#[test]
fn the_config_load_walk_follows_every_import_spelling() {
    let readers = cached_regex(r"(^|[^A-Za-z0-9_])read_state\(");
    let source = |path: &str, text: &str| (path.to_string(), text.to_string());
    let sources = [
        source(
            "crates/core/src/config/mod.rs",
            "use crate::alpha;\nuse crate::owner::{by_import, renamed as other};\nuse crate::{beta::thing, owner as o};\nfn load() { alpha::run(); crate::gamma::go(); by_import(); other(); o::through_alias(); crate::owner::by_path(); }",
        ),
        source(
            "crates/core/src/alpha.rs",
            "fn run() { crate::delta::deep(); }",
        ),
        source("crates/core/src/beta.rs", "pub fn thing() {}"),
        source("crates/core/src/gamma.rs", "pub fn go() {}"),
        source("crates/core/src/delta/mod.rs", "pub fn deep() {}"),
        source("crates/core/src/unnamed.rs", "pub fn never() {}"),
        source(
            "crates/core/src/owner.rs",
            "pub fn read_state() {}\npub fn by_import() {\n    BODY_A\n}\npub fn renamed() {\n    BODY_B\n}\npub fn through_alias() {\n    BODY_C\n}\npub fn by_path() {\n    BODY_D\n}\npub fn not_called() {\n    BODY_E\n}\npub fn globbed() {\n    BODY_F\n}\nimpl Limit {\n    pub fn of_limit() {\n        BODY_G\n    }\n}\npub fn by_super() {\n    BODY_I\n}\npub fn by_super_import() {\n    BODY_J\n}\npub fn passed() {\n    BODY_K\n}\npub fn passed_by_path() {\n    BODY_L\n}",
        ),
        source(
            "crates/core/src/globber.rs",
            "use crate::owner::*;\nuse crate::owner::Limit;\nuse crate::owner::passed;\nuse crate::run2::exec;\nfn g() { globbed(); Limit::of_limit(); exec::exec_fn(); [1].map(passed); [2].map(crate::owner::passed_by_path); }",
        ),
        source(
            "crates/core/src/run2/mod.rs",
            "pub fn read_state() {}\npub fn untouched() {\n    BODY_M\n}",
        ),
        source(
            "crates/core/src/run2/exec.rs",
            "pub fn exec_fn() {\n    BODY_H\n}",
        ),
        source(
            "crates/core/src/config/sub.rs",
            "use super::super::owner::by_super_import;\nfn s() { super::super::owner::by_super(); by_super_import(); super::super::epsilon::go(); }",
        ),
        source("crates/core/src/epsilon.rs", "pub fn go() {}"),
    ];
    let mut sources = sources.to_vec();
    sources[0]
        .1
        .push_str("\nfn more() { crate::globber::g(); }");
    let code = config_load_code_in(&sources, readers);
    let owned = |path: &str| path.ends_with("owner.rs") || path.contains("/run2/");
    let mut whole: Vec<&str> = code
        .iter()
        .filter(|(path, _)| !owned(path))
        .map(|(path, _)| path.as_str())
        .collect();
    whole.sort_unstable();
    assert_eq!(
        whole,
        [
            "crates/core/src/alpha.rs",
            "crates/core/src/beta.rs",
            "crates/core/src/config/mod.rs",
            "crates/core/src/config/sub.rs",
            "crates/core/src/delta/mod.rs",
            "crates/core/src/epsilon.rs",
            "crates/core/src/gamma.rs",
            "crates/core/src/globber.rs",
        ]
    );
    let mut bodies: Vec<String> = code
        .iter()
        .filter(|(path, _)| owned(path))
        .map(|(_, body)| body.trim().trim_end_matches('}').trim().to_string())
        .collect();
    bodies.sort_unstable();
    assert_eq!(
        bodies,
        [
            "BODY_A", "BODY_B", "BODY_C", "BODY_D", "BODY_F", "BODY_G", "BODY_H", "BODY_I",
            "BODY_J", "BODY_K", "BODY_L"
        ]
    );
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
    // `run` defines a reader, so only the functions the load calls in it are
    // read, `fixed_limit` among them, and never the whole module.
    let run_parts: Vec<&(String, String)> = code
        .iter()
        .filter(|(path, _)| path.contains("crates/core/src/run/"))
        .collect();
    assert!(
        run_parts
            .iter()
            .any(|(path, body)| path.ends_with("run/fixed_limit.rs") && body.contains("OVERRIDE")),
        "the load's call of run::fixed_limit is read: {run_parts:#?}"
    );
    assert!(
        run_parts
            .iter()
            .all(|(_, body)| !body.contains("UNTIMED_CHILDREN")),
        "the run module is read only for the functions the load calls: {run_parts:#?}"
    );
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
