use super::HookShell;
use crate::test_helpers::test_sources::{
    cached_regex, function_bodies, is_cfg_off_windows, is_test_source_path, production_half,
    workspace_sources,
};
use std::path::Path;

/// Run `script` through the shell a hook runs through, with `env` set.
fn run(script: &str, env: &[(&str, &str)]) -> std::process::Output {
    let mut command = crate::tool_detect::shell_command(script, None).expect("shell command");
    for (key, value) in env {
        command.env(key, value);
    }
    command.recorded_output().expect("the shell starts")
}

#[test]
fn a_variable_is_expanded_into_the_appended_line() {
    let shell = HookShell::on_this_host();
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out file.txt");
    let script = [
        shell.append_line(&format!("KEY={}", shell.var("HOOK_SHELL_KEY")), &out),
        shell.append_line(&format!("[{}]", shell.var("HOOK_SHELL_UNSET")), &out),
        shell.append_line("once:1.2.3", &out),
    ]
    .join("\n");
    let output = run(&script, &[("HOOK_SHELL_KEY", "value")]);
    assert!(output.status.success(), "{output:?}");
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        ["KEY=value", "[]", "once:1.2.3"],
        "each line holds the text and nothing else; got {text:?}"
    );
}

#[test]
fn write_line_replaces_the_file() {
    let shell = HookShell::on_this_host();
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out.txt");
    std::fs::write(&out, "old\n").unwrap();
    let output = run(&shell.write_line("new", &out), &[]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim_end(), "new");
}

#[test]
fn a_literal_keeps_a_dollar_reference_as_written() {
    let shell = HookShell::on_this_host();
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out.txt");
    let output = run(
        &shell.write_literal("$HOOK_SHELL_KEY", &out),
        &[("HOOK_SHELL_KEY", "expanded")],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(&out).unwrap().trim_end(),
        "$HOOK_SHELL_KEY"
    );
}

#[test]
fn an_appended_variable_is_written_as_data() {
    let shell = HookShell::on_this_host();
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out.txt");
    let pwned = tmp.path().join("pwned.txt");
    let value = format!(
        "x\" & echo INJECTED > \"{}\" | '; $(echo SUB) `echo TICK` %PATH% ^",
        pwned.display()
    );
    let script = [
        shell.append_env("E=", "HOOK_SHELL_VALUE", &out),
        shell.append_literal("after {{ .Name }}", &out),
    ]
    .join("\n");
    let output = run(&script, &[("HOOK_SHELL_VALUE", &value)]);
    assert!(output.status.success(), "{output:?}");
    assert!(!pwned.exists(), "the value ran as a command");
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [format!("E={value}").as_str(), "after {{ .Name }}"],
    );
}

#[test]
fn the_file_a_variable_names_is_copied() {
    let shell = HookShell::on_this_host();
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("report file.json");
    std::fs::write(&source, "{\"ok\":true}").unwrap();
    let out = tmp.path().join("copy.json");
    let output = run(
        &shell.write_file_named_by("HOOK_SHELL_FILE", &out),
        &[("HOOK_SHELL_FILE", &source.display().to_string())],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "{\"ok\":true}");
}

#[test]
fn succeed_and_fail_ignore_their_arguments() {
    let shell = HookShell::on_this_host();
    let ok = run(&shell.succeed("some args"), &[]);
    assert!(ok.status.success(), "{ok:?}");
    assert!(ok.stdout.is_empty(), "{ok:?}");
    let failed = run(&shell.fail("some args"), &[]);
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
}

#[test]
fn print_writes_the_expanded_text_to_stdout() {
    let shell = HookShell::on_this_host();
    let output = run(
        &shell.print(&shell.var("HOOK_SHELL_KEY")),
        &[("HOOK_SHELL_KEY", "printed")],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        "printed"
    );
}

/// The words of a hook command that only `sh` reads, found in one function
/// body's string literals. A body that builds part of its commands through
/// [`HookShell`] also holds literals that are data (an error text, an
/// expected value), so there only a literal written as a command is read:
/// the argument of `cmd:`, `Simple(`, `structured(`, `secret_hook(` or
/// `cmd_hook(`, or a YAML text holding `cmd:`.
fn posix_only_hook_words(body: &str) -> Vec<String> {
    let commands_only = body.contains("HookShell");
    let command_position = cached_regex(
        r"(?:\bcmd:|Simple\(|\bstructured\(|secret_hook\(|cmd_hook\()\s*(?:&\s*)?(?:format!\(\s*)?$",
    );
    let literal = cached_regex(r##"(?s)r#".*?"#|r"[^"]*"|"(?:[^"\\]|\\.)*""##);
    let printf = cached_regex(r#"\bprintf\b|\bsh\s+-c\b|\$\(|\bcat\s+["'$/]"#);
    let leading_bool = cached_regex(
        r"^\s*(?:true|false|touch|test|rm|cp|mv|ls|pwd|sleep|grep|sed|awk|head|tail|wc)\s+[^\s\\|]",
    );
    // `mkdir -p`, `export X=`, a `[ -f … ]` test, a `;` between two commands
    // and `exit N;`: `cmd.exe` makes a directory named `-p`, has no
    // `export` or `[`, and reads `;` as part of the text.
    let posix_shape = cached_regex(
        r#"\bmkdir\s+-p\b|\bexport\s+[A-Za-z_]\w*=|(?:^|["\s;&|(])\[\s+-[A-Za-z]\s|;\s*(?:echo|exit|cd|mkdir|printf|true|false|touch|test|rm|cp|mv|ls|pwd|cat|sleep|grep|sed|awk|head|tail|wc|export)\b|\bexit\s+\d+\s*;"#,
    );
    let template_block = cached_regex(r"(?s)\{\{.*?\}\}");
    let chained_bool = cached_regex(
        r"(?:&&|\|\||[;|(])\s*(?:true|false|touch|test|rm|cp|mv|ls|pwd|sleep|grep|sed|awk|head|tail|wc)(?:\s|$)",
    );
    let variable = cached_regex(r"\$\{?[A-Za-z_][A-Za-z0-9_]*");
    let shell_line = cached_regex(r"\becho\b|>|&&|\bprintf\b|\bcmd:|\bhooks:");
    let bare_bool_cmd = cached_regex(
        r#"(?:\bcmd:|Simple\(|\bstructured\(|secret_hook\()\s*(?:format!\(\s*)?"(?:true|false|ls|pwd)(?:"|\s)"#,
    );
    let mut found = Vec::new();
    for m in bare_bool_cmd.find_iter(body) {
        found.push(m.as_str().to_string());
    }
    for m in literal.find_iter(body) {
        let text = m.as_str();
        if commands_only && !command_position.is_match(&body[..m.start()]) && !text.contains("cmd:")
        {
            continue;
        }
        // A template's own `printf` is not a shell command.
        let posix = printf.is_match(&template_block.replace_all(text, ""))
            || text.contains("/dev/null")
            || leading_bool.is_match(text.trim_matches('"'))
            || chained_bool.is_match(text.trim_matches('"'))
            || posix_shape.is_match(text)
            || (variable.is_match(text) && shell_line.is_match(text));
        if posix {
            found.push(text.to_string());
        }
    }
    found
}

/// Whether a body builds a hook: in Rust, or as an anodizer hook list in a
/// YAML config. A snap's own `hooks:` map is not one.
fn builds_a_hook(body: &str) -> bool {
    cached_regex(
        r"\b(?:HookEntry|StructuredHook|HooksConfig|run_hooks|structured\(|secret_hook\()|\b(?:on_error|on_rollback|before_publish|hooks):\s*Some\(|\b(?:before|after|before_publish):\s*\n\s*hooks:|\b(?:on_error|on_rollback):\s*\n\s*-",
    )
    .is_match(body)
}

/// The byte ranges of the inline `mod … {` bodies in `text` whose
/// attributes keep them off Windows.
fn modules_gated_off_windows(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut spans = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let trimmed = line.trim();
        let opens_module = (trimmed.starts_with("mod ") || trimmed.starts_with("pub mod "))
            && trimmed.ends_with('{');
        if !opens_module
            || !text[..start]
                .lines()
                .rev()
                .map(str::trim)
                .take_while(|l| l.starts_with("#[") || l.starts_with("//"))
                .any(is_cfg_off_windows)
        {
            continue;
        }
        let mut depth = 0usize;
        for (i, c) in text[start..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        spans.push(start..start + i);
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    spans
}

/// The attribute and comment lines right above `body` in `text`.
fn attributes_above<'a>(text: &'a str, body: &str) -> Vec<&'a str> {
    let Some(at) = text.find(body) else {
        return Vec::new();
    };
    text[..at]
        .lines()
        .rev()
        .map(str::trim)
        .take_while(|line| line.starts_with("#[") || line.starts_with("//"))
        .collect()
}

/// The test code of one source: the whole file for a test source or an
/// integration test, the text after the production half otherwise.
fn test_part(path: &Path, text: &str) -> String {
    let integration = path.components().any(|c| c.as_os_str() == "tests");
    if integration || is_test_source_path(path) {
        text.to_string()
    } else {
        text[production_half(text).len()..].to_string()
    }
}

/// Every test body that writes a `sh`-only word into a hook command and
/// runs on Windows, as `path: words`.
fn posix_hook_commands_outside_the_fixture(sources: &[(String, String)]) -> Vec<String> {
    let mut offenders = Vec::new();
    for (name, text) in sources {
        // The scan's own needles and their fixtures.
        if name.ends_with("test_helpers/shell_script/tests.rs") {
            continue;
        }
        let part = test_part(Path::new(name), text);
        if text
            .lines()
            .take_while(|l| l.starts_with("//") || l.starts_with("#!") || l.trim().is_empty())
            .any(is_cfg_off_windows)
        {
            continue;
        }
        let gated_modules = modules_gated_off_windows(&part);
        for body in function_bodies(&part) {
            let inside_gated_module = part
                .find(body.as_str())
                .is_some_and(|at| gated_modules.iter().any(|span| span.contains(&at)));
            if !builds_a_hook(&body)
                || inside_gated_module
                || body.contains("shell_name(")
                || attributes_above(&part, &body)
                    .iter()
                    .any(|a| is_cfg_off_windows(a))
            {
                continue;
            }
            let words = posix_only_hook_words(&body);
            if !words.is_empty() {
                let first = body.lines().next().unwrap_or("").trim();
                offenders.push(format!("{name}: {first}: {words:?}"));
            }
        }
    }
    offenders
}

/// A hook command in a test runs through `cmd.exe` on a Windows host with
/// no `sh`, so a test that runs there builds every `sh`-only piece of it
/// through [`HookShell`], or reads `tool_detect::shell_name` itself, or is
/// gated off Windows.
#[test]
fn every_hook_command_a_test_writes_runs_under_both_shells() {
    let root = crate::test_helpers::docs_pages::repo_root();
    let sources: Vec<(String, String)> = workspace_sources()
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).unwrap();
            let name = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .display()
                .to_string()
                .replace('\\', "/");
            (name, text)
        })
        .collect();
    let offenders = posix_hook_commands_outside_the_fixture(&sources);
    assert!(
        offenders.is_empty(),
        "a test writes a hook command only sh reads; build it through \
         test_helpers::shell_script::HookShell (see .claude/rules/test-shell-fixtures.md):\n{}",
        offenders.join("\n")
    );
}

#[test]
fn a_posix_only_hook_command_is_reported_in_every_spelling() {
    let src = |body: &str| {
        vec![(
            "crates/x/src/tests.rs".to_string(),
            format!("#[test]\nfn t() {{\n{body}\n}}\n"),
        )]
    };
    for body in [
        r#"    let h = HookEntry::Simple("printf '%s' x".to_string());"#,
        r#"    let h = StructuredHook { cmd: "true".to_string(), ..Default::default() };"#,
        r#"    let h = structured("false", None);"#,
        r#"    let h = secret_hook("true {{ .Env.T }}");"#,
        r#"    let h = HookEntry::Simple(format!("echo x > /dev/null"));"#,
        r#"    let h = HookEntry::Simple(format!("echo {k}=${k} >> {out}"));"#,
        r#"    let h = HookEntry::Simple(format!("echo \"$ANODIZER_ARTIFACT\" >> {out}"));"#,
        r#"    let h = HookEntry::Simple("a && true".into());"#,
        "    let cfg = r#\"\nbefore:\n  hooks:\n    - cmd: echo \"$X\"\n\"#;",
        r#"    let p = PublishConfig { on_error: Some(vec![cmd_hook(&format!("printf 'fired\n' >> {o}"))]) };"#,
        r#"    let h = HookEntry::Simple(r"sh -c 'exit 1'".into());"#,
        r#"    let h = HookEntry::Simple(format!("test $(wc -c < {p}) -ge 2"));"#,
        r#"    let p = PublishConfig { on_rollback: Some(vec![cmd_hook("cat "$F" > out")]) };"#,
        r#"    let h = HookEntry::Simple(format!("touch {p}"));"#,
        r#"    let h = StructuredHook { cmd: format!("test -d {d} && x {p}"), ..Default::default() };"#,
        r#"    let h = HookEntry::Simple(format!("x {d} && touch {p}"));"#,
        r#"    let h = StructuredHook { cmd: "ls".to_string(), ..Default::default() };"#,
        r#"    let h = HookEntry::Simple("pwd".into());"#,
        r#"    let h = HookEntry::Simple("echo a; echo b".into());"#,
        r#"    let h = HookEntry::Simple(format!("mkdir -p {d}"));"#,
        r#"    let h = HookEntry::Simple(format!("[ -f {d} ]"));"#,
        r#"    let h = HookEntry::Simple("export X=1".into());"#,
        r#"    let h = HookEntry::Simple("echo x
exit 3;".into());"#,
        "    let shell = HookShell::on_this_host();\n    let a = HookEntry::Simple(shell.succeed(\"\"));\n    let h = HookEntry::Simple(\"printf x\".into());",
    ] {
        assert_eq!(
            posix_hook_commands_outside_the_fixture(&src(body)).len(),
            1,
            "not reported: {body}"
        );
    }
}

/// `not(unix)`, `not(target_os = "macos")` and `any(…)` hold on Windows,
/// so a test or module under one of them is read.
#[test]
fn a_cfg_that_holds_on_windows_does_not_hide_a_hook_command() {
    for text in [
        "#[cfg(not(unix))]\n#[test]\nfn t() {\n    let h = HookEntry::Simple(\"printf x\".into());\n}\n",
        "#[cfg(not(target_os = \"macos\"))]\nmod m {\n    #[test]\n    fn t() {\n        let h = HookEntry::Simple(\"printf x\".into());\n    }\n}\n",
        "#[cfg(any(unix, windows))]\n#[test]\nfn t() {\n    let h = HookEntry::Simple(\"printf x\".into());\n}\n",
        "#![cfg(not(unix))]\n#[test]\nfn t() {\n    let h = HookEntry::Simple(\"printf x\".into());\n}\n",
    ] {
        let reported = posix_hook_commands_outside_the_fixture(&[(
            "crates/x/src/tests.rs".to_string(),
            text.to_string(),
        )]);
        assert_eq!(reported.len(), 1, "not reported: {text}");
    }
}

#[test]
fn a_function_after_a_module_gated_off_windows_is_still_read() {
    let text = "#[cfg(unix)]\nmod unix_only {\n    #[test]\n    fn a() {\n        let h = HookEntry::Simple(format!(\"touch {p}\"));\n    }\n}\n\n#[test]\nfn b() {\n    let h = HookEntry::Simple(format!(\"touch {p}\"));\n}\n";
    let reported = posix_hook_commands_outside_the_fixture(&[(
        "crates/x/src/tests.rs".to_string(),
        text.to_string(),
    )]);
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert!(reported[0].contains("fn b()"), "{reported:?}");
}

#[test]
fn a_hook_command_through_the_fixture_or_gated_off_windows_passes() {
    let one = |text: &str| vec![("crates/x/src/tests.rs".to_string(), text.to_string())];
    for text in [
        "#[test]\nfn t() {\n    let shell = HookShell::on_this_host();\n    let h = HookEntry::Simple(shell.succeed(\"\"));\n    let k = \"true\";\n}\n",
        "#[cfg(unix)]\n#[test]\nfn t() {\n    let h = HookEntry::Simple(\"printf x\".into());\n}\n",
        "#[test]\nfn t() {\n    let hook = if shell_name(None) == \"cmd\" { \"exit /b 1\" } else { \"false\" };\n    let h = HookEntry::Simple(hook.into());\n}\n",
        "#![cfg(unix)]\n#[test]\nfn t() {\n    let h = HookEntry::Simple(\"printf x\".into());\n}\n",
        "#[test]\nfn t() {\n    let h = HookEntry::Simple(\"echo hi\".into());\n    assert!(m.contains(\"$DEPLOY_TOKEN\"));\n    v.set(\"IsSnapshot\", \"true\");\n}\n",
        "#[test]\nfn t() {\n    let x = \"printf '%s' $Y\";\n}\n",
        "#[test]\nfn t() {\n    let h = HookEntry::Simple(\"echo {{ printf \\\"%d\\\" 1 }}\".into());\n}\n",
        "#[test]\nfn t() {\n    vars.set_structured(\"N\", v);\n    let x = \"printf '%s' $Y\";\n}\n",
        "#[test]\nfn t() {\n    let y = r#\"\napps:\n  a:\n    command: echo $SNAP\nhooks:\n  install: {}\n\"#;\n}\n",
        "#[cfg(unix)]\n#[cfg(test)]\nmod unix_only {\n    #[test]\n    fn t() {\n        let h = HookEntry::Simple(format!(\"touch {}\", p));\n    }\n}\n",
        "#[test]\nfn t() {\n    let c: HooksConfig = x;\n    assert_eq!(cell, \"false \\\\| list of string\");\n}\n",
        "#[test]\nfn t() {\n    let shell = HookShell::on_this_host();\n    let error = format!(\"'; echo INJECTED > {p}; ' $(echo SUB)\");\n    let h = cmd_hook(&shell.append_env(\"\", \"E\", &out));\n}\n",
        "#[cfg(all(test, unix))]\nmod m {\n    #[test]\n    fn t() {\n        let h = HookEntry::Simple(\"mkdir -p x\".into());\n    }\n}\n",
        "#[cfg(target_os = \"linux\")]\n#[test]\nfn t() {\n    let h = HookEntry::Simple(\"export X=1\".into());\n}\n",
        "#[cfg(not(windows))]\n#[test]\nfn t() {\n    let h = HookEntry::Simple(\"ls\".into());\n}\n",
        "#[test]\nfn t() {\n    let h = HookEntry::Simple(\"echo a& echo b\".into());\n}\n",
    ] {
        assert!(
            posix_hook_commands_outside_the_fixture(&one(text)).is_empty(),
            "reported: {text}"
        );
    }
}
