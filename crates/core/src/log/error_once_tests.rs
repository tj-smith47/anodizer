//! A failure is printed once.
//!
//! The run's final error (`main`) prints the error a command returns, with
//! its causes. A body that logs an error line and then returns that same
//! failure prints it twice: `log.error(&msg); bail!(msg)`, or
//! `log.error(&format!("… {e:#}")); return Err(e)`. The scan reports a body
//! that logs a value at error level and later returns an error built from
//! the same name.

use crate::test_helpers::test_sources::{cached_regex, production_corpus, without_comments};

/// The names a body logs through `.error(` and then returns as its error.
fn printed_then_returned(body: &str) -> Vec<String> {
    let body = without_comments(body);
    let logged = cached_regex(
        r"\.error\(\s*&?\s*(?:format!\((?s:(?P<fmt>.*?))\)\s*\)|(?P<name>[A-Za-z_][A-Za-z0-9_]*)\s*\))",
    );
    let mut found = Vec::new();
    for cap in logged.captures_iter(&body) {
        let at = cap.get(0).unwrap().end();
        let rest = &body[at..];
        let mut names: Vec<String> = Vec::new();
        if let Some(name) = cap.name("name") {
            names.push(name.as_str().to_string());
        }
        if let Some(fmt) = cap.name("fmt") {
            let arg = cached_regex(
                r"\{([A-Za-z_][A-Za-z0-9_]*)(?::[^}]*)?\}|,\s*([A-Za-z_][A-Za-z0-9_]*)\s*(?:,|$)",
            );
            for a in arg.captures_iter(fmt.as_str()) {
                if let Some(n) = a.get(1).or_else(|| a.get(2)) {
                    names.push(n.as_str().to_string());
                }
            }
        }
        for name in names {
            let n = regex::escape(&name);
            let returned = cached_regex(format!(
                r"(?:bail!|anyhow!)\((?:[^;]*?[{{,(\s])?{n}\b|Err\(\s*{n}\s*[)\.]|Err\(\s*anyhow::anyhow!\(\s*{n}\b"
            ));
            if returned.is_match(rest) && !found.contains(&name) {
                found.push(name);
            }
        }
    }
    found
}

#[test]
fn no_body_logs_a_failure_and_returns_it_too() {
    let mut reports = Vec::new();
    for source in production_corpus() {
        for body in &source.bodies {
            for name in printed_then_returned(body) {
                let head = body.lines().next().unwrap_or_default().trim();
                reports.push(format!(
                    "{}: `{head}` logs `{name}` at error level and returns it",
                    source.path.display()
                ));
            }
        }
    }
    assert!(
        reports.is_empty(),
        "the run's final error prints a returned failure; log it or return it, not both:\n{}",
        reports.join("\n")
    );
}

#[test]
fn a_failure_logged_and_returned_is_found_in_every_spelling() {
    let reported = [
        "fn a() -> Result<()> { let msg = m(); log.error(&msg); anyhow::bail!(msg) }",
        "fn b() -> Result<()> { let msg = m(); log.error(&msg); bail!(\"{msg}\") }",
        "fn c() -> Result<()> { match f() { Err(e) => { log.error(&format!(\"{name} failed: {e:#}\")); return Err(e); } } }",
        "fn d() -> Result<()> { if let Err(e) = f() { log.error(&format!(\"failed: {:#}\", e)); return Err(e.context(\"x\")); } }",
        "fn e() -> Result<()> { log.error(&msg); Err(anyhow::anyhow!(msg)) }",
    ];
    for body in reported {
        assert!(
            !printed_then_returned(body).is_empty(),
            "not reported: {body}"
        );
    }
    let passes = [
        "fn f() -> Result<()> { anyhow::bail!(shortfall.message()) }",
        "fn g() -> Result<()> { log.error(&line); bail!(\"{} checks failed\", count) }",
        "fn h() -> Result<()> { Err(e) => return Err(e) }",
        "fn i() { // log.error(&msg); bail!(msg)\n }",
        "fn j() -> Result<()> { for f in &failures { log.error(f); } bail!(\"{n} failures\") }",
    ];
    for body in passes {
        assert!(printed_then_returned(body).is_empty(), "reported: {body}");
    }
}
