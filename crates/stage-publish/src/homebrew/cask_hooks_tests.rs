//! Cask lifecycle hooks: the `*_steps` bodies, the deprecated raw Ruby
//! bodies, which one is written, and the `StagedPath` / `AppDir` variables,
//! on the top-level `homebrew_casks:` cask and on a crate's cask, in a
//! single-crate, a lockstep and a per-crate config.

use super::tests::art_with_url_sha;
use anodizer_core::artifact::ArtifactKind;
use anodizer_core::config::{
    Config, CrateConfig, HomebrewCaskConfig, HomebrewCaskHook, HomebrewCaskHooks, PublishConfig,
    WorkspaceConfig,
};
use anodizer_core::context::{Context, ContextOptions};
use anodizer_core::log::{LogCapture, LogLevel};

#[derive(Clone, Copy, Debug)]
pub(super) enum Mode {
    SingleCrate,
    Lockstep,
    PerCrate,
}

const MODES: [Mode; 3] = [Mode::SingleCrate, Mode::Lockstep, Mode::PerCrate];

fn hook(
    install_steps: Option<&str>,
    install: Option<&str>,
    uninstall_steps: Option<&str>,
    uninstall: Option<&str>,
) -> Option<HomebrewCaskHook> {
    Some(HomebrewCaskHook {
        install_steps: install_steps.map(str::to_string),
        uninstall_steps: uninstall_steps.map(str::to_string),
        install: install.map(str::to_string),
        uninstall: uninstall.map(str::to_string),
    })
}

fn cask_with(hooks: HomebrewCaskHooks) -> HomebrewCaskConfig {
    HomebrewCaskConfig {
        name: Some("mytool".to_string()),
        description: Some("Release automation for Rust projects".to_string()),
        homepage: Some("https://acme.example/".to_string()),
        hooks: Some(hooks),
        ..Default::default()
    }
}

fn crate_config(name: &str, cask: Option<&HomebrewCaskConfig>) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        publish: cask.map(|c| PublishConfig {
            homebrew_cask: Some(c.clone()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A context in `mode` whose crate `mytool` carries `crate_cask` and whose
/// top-level `homebrew_casks:` holds `top_cask`, with a macOS archive for
/// `mytool`. Lockstep and per-crate add a second crate, `other`. The context
/// is a live release (no dry run, no snapshot), so the residual-delimiter
/// guard runs in its strict form.
fn ctx_in(
    mode: Mode,
    crate_cask: Option<&HomebrewCaskConfig>,
    top_cask: Option<&HomebrewCaskConfig>,
) -> Context {
    let mytool = crate_config("mytool", crate_cask);
    let mut config = Config {
        project_name: "mytool".to_string(),
        homebrew_casks: top_cask.map(|c| vec![c.clone()]),
        ..Default::default()
    };
    match mode {
        Mode::SingleCrate => config.crates = vec![mytool],
        Mode::Lockstep => config.crates = vec![mytool, crate_config("other", None)],
        Mode::PerCrate => {
            config.workspaces = Some(vec![WorkspaceConfig {
                name: "ws".to_string(),
                crates: vec![mytool, crate_config("other", None)],
                ..Default::default()
            }])
        }
    }
    let mut ctx = Context::new(config, ContextOptions::default());
    for (key, value) in [
        ("Version", "1.2.3"),
        ("RawVersion", "1.2.3"),
        ("Tag", "v1.2.3"),
    ] {
        ctx.template_vars_mut().set(key, value);
    }
    let mut art = art_with_url_sha(
        ArtifactKind::Archive,
        "mytool-darwin.tar.gz",
        "aarch64-apple-darwin",
        "https://e.com/mytool-darwin.tar.gz",
        "d".repeat(64).as_str(),
    );
    art.crate_name = "mytool".to_string();
    art.metadata
        .insert("format".to_string(), "tar.gz".to_string());
    ctx.artifacts.add(art);
    ctx
}

/// The rendered cask for `hooks`, once from a crate's cask and once from the
/// top-level `homebrew_casks:` entry, in `mode`.
pub(super) fn render_both(mode: Mode, hooks: &HomebrewCaskHooks) -> [(String, String); 2] {
    let cask = cask_with(hooks.clone());
    let crate_ctx = ctx_in(mode, Some(&cask), None);
    let per_crate =
        super::render_homebrew_cask_for_crate(&crate_ctx, "mytool", &crate_ctx.logger("publish"))
            .unwrap_or_else(|e| panic!("{mode:?}: crate cask render failed: {e:#}"))
            .expect("crate cask configured")
            .content;
    let top_ctx = ctx_in(mode, None, Some(&cask));
    let top = super::publish_top::render_top_level_cask_entry(
        &top_ctx,
        0,
        &cask,
        &top_ctx.logger("publish"),
    )
    .unwrap_or_else(|e| panic!("{mode:?}: top-level cask render failed: {e:#}"))
    .expect("top-level cask applies")
    .content;
    [
        (format!("{mode:?} crate cask"), per_crate),
        (format!("{mode:?} top-level cask"), top),
    ]
}

/// Every `*_steps` body is written under its `_steps` stanza, with
/// `{{ .StagedPath }}` and `{{ .AppDir }}` rendered to Homebrew's own
/// `{{staged_path}}` and `{{appdir}}` tokens, another Homebrew token written
/// as a quoted literal (`{{ "{{version}}" }}`) or inside `{% raw %}` passed
/// through, and the context's variables rendered as usual. The guard lets
/// Homebrew's tokens through on a live release. The bodies are the
/// `hooks_steps` case of the upstream `TestFullPipe`.
#[test]
fn steps_hooks_are_written_under_their_steps_stanzas_with_the_homebrew_tokens() {
    for version_token in [r#"{{ "{{version}}" }}"#, "{% raw %}{{version}}{% endraw %}"] {
        steps_hooks_render_with(version_token);
    }
}

/// The four `*_steps` bodies of the upstream `hooks_steps` case, with
/// Homebrew's `{{version}}` token written as `version_token`.
pub(super) fn upstream_steps_hooks(version_token: &str) -> HomebrewCaskHooks {
    HomebrewCaskHooks {
        pre: hook(
            Some(&format!(
                "mkdir_p \"{{{{ .StagedPath }}}}/etc\"\nwrite_file \"{{{{ .StagedPath }}}}/v\", \"{version_token}\""
            )),
            None,
            Some("remove \"{{ .AppDir }}/{{ .ProjectName }}.app\""),
            None,
        ),
        post: hook(
            Some(
                "on_macos do\n  run \"/usr/bin/xattr\", args: [\"-dr\", \"com.apple.quarantine\", \"{{ .StagedPath }}/{{ .ProjectName }}\"]\nend",
            ),
            None,
            Some("remove \"~/.config/{{ ProjectName }}\", recursive: true"),
            None,
        ),
    }
}

fn steps_hooks_render_with(version_token: &str) {
    let hooks = upstream_steps_hooks(version_token);
    let want = "  preflight_steps do
    mkdir_p \"{{staged_path}}/etc\"
    write_file \"{{staged_path}}/v\", \"{{version}}\"
  end

  postflight_steps do
    on_macos do
      run \"/usr/bin/xattr\", args: [\"-dr\", \"com.apple.quarantine\", \"{{staged_path}}/mytool\"]
    end
  end

  uninstall_preflight_steps do
    remove \"{{appdir}}/mytool.app\"
  end

  uninstall_postflight_steps do
    remove \"~/.config/mytool\", recursive: true
  end
";
    for mode in MODES {
        for (label, cask) in render_both(mode, &hooks) {
            assert!(cask.contains(want), "{version_token} {label}:\n{cask}");
            assert!(!cask.contains("preflight do"), "{label}:\n{cask}");
            assert!(!cask.contains("postflight do"), "{label}:\n{cask}");
        }
    }
}

/// The deprecated raw Ruby bodies keep the old stanzas and are rendered
/// through the template engine, and a `#{staged_path}` or `#{appdir}`
/// interpolation written in the body passes through untouched.
#[test]
fn legacy_hooks_keep_the_old_stanzas_and_are_rendered() {
    let hooks = HomebrewCaskHooks {
        pre: hook(
            None,
            Some("system_command \"/usr/bin/true\", args: [\"{{ .Version }}\"]"),
            None,
            Some("system_command \"/bin/rm\", args: [\"#{appdir}/x\"]"),
        ),
        post: hook(
            None,
            Some(
                "system_command \"/usr/bin/xattr\", args: [\"#{staged_path}/{{ .ProjectName }}\"]",
            ),
            None,
            Some("system_command \"/bin/echo\", args: [\"#{staged_path}\"]"),
        ),
    };
    let want = "  preflight do
    system_command \"/usr/bin/true\", args: [\"1.2.3\"]
  end

  postflight do
    system_command \"/usr/bin/xattr\", args: [\"#{staged_path}/mytool\"]
  end

  uninstall_preflight do
    system_command \"/bin/rm\", args: [\"#{appdir}/x\"]
  end

  uninstall_postflight do
    system_command \"/bin/echo\", args: [\"#{staged_path}\"]
  end
";
    for mode in MODES {
        for (label, cask) in render_both(mode, &hooks) {
            assert!(cask.contains(want), "{label}:\n{cask}");
            assert!(!cask.contains("_steps do"), "{label}:\n{cask}");
        }
    }
}

/// `StagedPath` or `AppDir` in Ruby the user wrote outside an install steps
/// stanza fails naming the field and the two forms that work: a variable
/// in a deprecated hook body, where it could end up in code, a comment or a
/// single-quoted string, and one in a `custom_block` line outside its
/// steps stanzas. A steps stanza the `custom_block` opens writes the
/// variables as Homebrew's tokens, and a Homebrew token written there with
/// `{% raw %}` passes the guard.
#[test]
fn a_step_variable_in_user_ruby_is_written_only_inside_a_steps_stanza() {
    for (label, cask, field) in [
        (
            "deprecated hook",
            cask_with(HomebrewCaskHooks {
                pre: None,
                post: hook(
                    None,
                    Some("set_permissions {{ .StagedPath }}/bin/x, \"0755\"\nputs '{{ .AppDir }}/y'"),
                    None,
                    None,
                ),
            }),
            "cask.hooks.post.install",
        ),
        (
            "custom block outside a steps stanza",
            HomebrewCaskConfig {
                custom_block: Some("STAGED = \"{{ .StagedPath }}\".freeze".to_string()),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.custom_block",
        ),
        (
            "custom block after its steps stanza",
            HomebrewCaskConfig {
                custom_block: Some(
                    "postflight_steps do\n  run \"{{ .StagedPath }}/x\"\nend\nX = \"{{ .AppDir }}\""
                        .to_string(),
                ),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.custom_block",
        ),
    ] {
        for mode in MODES {
            let crate_ctx = ctx_in(mode, Some(&cask), None);
            let err = super::render_homebrew_cask_for_crate(
                &crate_ctx,
                "mytool",
                &crate_ctx.logger("publish"),
            )
            .map(|_| ())
            .expect_err(label);
            let err = format!("{err:#}");
            for want in [field, "outside an install steps stanza", "#{", "*_steps stanza"] {
                assert!(err.contains(want), "{mode:?} {label}: {want}: {err}");
            }
        }
    }
    let cask = HomebrewCaskConfig {
        custom_block: Some(
            "postflight_steps do\n  symlink \"{{ .StagedPath }}/x\", \"{{ .AppDir }}/x\"\n  \
             write_file \"{% raw %}{{staged_path}}{% endraw %}/v\", <<~EOS\n    end\n  EOS\nend"
                .to_string(),
        ),
        ..cask_with(HomebrewCaskHooks::default())
    };
    let want = "  postflight_steps do
    symlink \"{{staged_path}}/x\", \"{{appdir}}/x\"
    write_file \"{{staged_path}}/v\", <<~EOS
    end
    EOS
  end
";
    for mode in MODES {
        let crate_ctx = ctx_in(mode, Some(&cask), None);
        let top_ctx = ctx_in(mode, None, Some(&cask));
        let crate_cask = super::render_homebrew_cask_for_crate(
            &crate_ctx,
            "mytool",
            &crate_ctx.logger("publish"),
        )
        .unwrap_or_else(|e| panic!("{mode:?}: crate cask render failed: {e:#}"))
        .expect("crate cask configured")
        .content;
        let top_cask = super::publish_top::render_top_level_cask_entry(
            &top_ctx,
            0,
            &cask,
            &top_ctx.logger("publish"),
        )
        .unwrap_or_else(|e| panic!("{mode:?}: top-level cask render failed: {e:#}"))
        .expect("top-level cask applies")
        .content;
        for (label, text) in [("crate cask", crate_cask), ("top-level cask", top_cask)] {
            assert!(text.contains(want), "{mode:?} {label}:\n{text}");
        }
    }
}

/// When both bodies of one hook are set, the steps body is written and the
/// deprecated one is left out; a blank steps body keeps the deprecated one;
/// a hook with neither writes nothing.
#[test]
fn a_steps_body_wins_over_the_deprecated_one_and_a_blank_one_does_not() {
    let hooks = HomebrewCaskHooks {
        pre: hook(
            Some("  \n "),
            Some("system_command \"/usr/bin/true\""),
            None,
            None,
        ),
        post: hook(
            Some("run \"/usr/bin/true\""),
            Some("system_command \"/usr/bin/false\""),
            None,
            None,
        ),
    };
    for mode in MODES {
        for (label, cask) in render_both(mode, &hooks) {
            assert!(
                cask.contains("  preflight do\n    system_command \"/usr/bin/true\"\n  end\n"),
                "{label}: a blank steps body keeps the deprecated one:\n{cask}"
            );
            assert!(
                cask.contains("  postflight_steps do\n    run \"/usr/bin/true\"\n  end\n"),
                "{label}: the steps body is written:\n{cask}"
            );
            assert!(
                !cask.contains("/usr/bin/false") && !cask.contains("postflight do"),
                "{label}: the deprecated body beside a steps body is left out:\n{cask}"
            );
            assert!(
                !cask.contains("uninstall_preflight") && !cask.contains("uninstall_postflight"),
                "{label}: an unset hook writes nothing:\n{cask}"
            );
        }
    }
}

/// A deprecated body is rendered even when its steps sibling is the one
/// written, so a template in it that does not render is still reported.
#[test]
fn a_deprecated_body_beside_a_steps_body_is_still_rendered() {
    let hooks = HomebrewCaskHooks {
        pre: None,
        post: hook(
            Some("run \"/usr/bin/true\""),
            Some("system_command \"{{ .NoSuchVariable }}\""),
            None,
            None,
        ),
    };
    let cask = cask_with(hooks);
    for mode in MODES {
        let ctx = ctx_in(mode, Some(&cask), None);
        let cap = LogCapture::new();
        let mut ctx = ctx;
        ctx.with_log_capture(cap.clone());
        let rendered =
            super::render_homebrew_cask_for_crate(&ctx, "mytool", &ctx.logger("publish"))
                .expect("render ok")
                .expect("cask configured")
                .content;
        assert!(
            rendered.contains("postflight_steps do") && !rendered.contains("NoSuchVariable"),
            "{mode:?}:\n{rendered}"
        );
        let warned: Vec<String> = cap
            .printed_messages(LogLevel::Warn)
            .into_iter()
            .filter(|m| m.contains("cask.hooks.post.install template"))
            .collect();
        assert_eq!(warned.len(), 1, "{mode:?}: {warned:?}");
    }
}

/// A generated cask whose four hooks are the given bodies, each written
/// under its `_steps` stanza when `steps` is set, with `caveats`.
fn generated(
    hooks: [Option<&str>; 4],
    steps: bool,
    caveats: Option<&str>,
) -> super::cask::GeneratedCask {
    let [
        preflight,
        postflight,
        uninstall_preflight,
        uninstall_postflight,
    ] = hooks.map(|body| body.map(|body| super::cask::CaskFlight { body, steps }));
    super::cask::generate_cask_parts(&super::cask::CaskParams {
        preflight,
        postflight,
        uninstall_preflight,
        uninstall_postflight,
        caveats,
        ..super::tests::empty_cask_params("x", "1.2.3")
    })
    .expect("cask generates")
}

/// A cask with no steps stanza, holding only `text`.
fn text_only(text: &str) -> super::cask::GeneratedCask {
    super::cask::GeneratedCask {
        text: text.to_string(),
        ..Default::default()
    }
}

/// The cask guard lets Homebrew's install steps tokens through and still
/// fails a template the engine left unrendered.
#[test]
fn the_cask_guard_passes_homebrew_tokens_and_fails_a_leaked_template() {
    let ctx = ctx_in(Mode::SingleCrate, None, None);
    let log = ctx.logger("publish");
    super::cask_template::finish_cask_text(
        &ctx,
        &log,
        generated(
            [
                None,
                Some(
                    "on_macos do\n  run \"{{staged_path}}/x\"\nend\nrun \"{{appdir}}\", args: [\"{{version.major}}\", \"{{HOMEBREW_PREFIX}}\"]",
                ),
                Some("remove \"{{appdir}}/x.app\""),
                None,
            ],
            true,
            None,
        ),
    )
    .expect("Homebrew tokens are cask text inside a steps stanza");
    for leaked in [
        "{{ .Tag }}",
        "{{Tag}}",
        "{{ staged_path }}",
        "{{ \"{{version}}\" }}",
    ] {
        let err = super::cask_template::finish_cask_text(
            &ctx,
            &log,
            text_only(&format!("url \"{leaked}\"\n")),
        )
        .expect_err(leaked);
        assert!(
            format!("{err:#}").contains("homebrew cask: unrendered template delimiter"),
            "{leaked}: {err:#}"
        );
    }
}

/// A lowercase `{{name}}` passes the guard only as one of Homebrew's own
/// placeholders inside an install steps stanza: in the url, the caveats, a
/// custom block or a raw Ruby hook it still fails, and so does a name
/// Homebrew does not expand.
#[test]
fn the_cask_guard_allows_homebrew_tokens_only_inside_a_steps_stanza() {
    let ctx = ctx_in(Mode::SingleCrate, None, None);
    let log = ctx.logger("publish");
    let staged = Some("run \"{{staged_path}}/x\"");
    for (label, cask) in [
        (
            "url",
            text_only("  url \"https://e.com/{{version}}/x.tgz\"\n"),
        ),
        (
            "caveats",
            generated([None; 4], true, Some("see {{appdir}}")),
        ),
        (
            "custom block",
            text_only("  def helper\n    \"{{staged_path}}\"\n  end\n"),
        ),
        (
            "raw Ruby hook",
            generated(
                [
                    None,
                    Some("system_command \"{{staged_path}}/x\""),
                    None,
                    None,
                ],
                false,
                None,
            ),
        ),
        (
            "caveats after a steps stanza",
            generated([None, staged, None, None], true, Some("{{version}}")),
        ),
        (
            "a name Homebrew does not expand",
            generated(
                [None, Some("run \"{{project_name}}\""), None, None],
                true,
                None,
            ),
        ),
    ] {
        let err = super::cask_template::finish_cask_text(&ctx, &log, cask).expect_err(label);
        assert!(
            format!("{err:#}").contains("homebrew cask: unrendered template delimiter"),
            "{label}: {err:#}"
        );
    }
}

/// A steps body keeps its bounds whatever Ruby it holds: an `end` at any
/// indent inside a heredoc, a nested `do … end` and a line that is exactly
/// the stanza's own `  end` do not close the stanza, so a Homebrew token
/// after them still passes, and one in the caveats after the stanza still
/// fails.
#[test]
fn a_steps_body_keeps_its_bounds_through_an_end_a_heredoc_and_a_nested_block() {
    let ctx = ctx_in(Mode::SingleCrate, None, None);
    let log = ctx.logger("publish");
    for (label, body) in [
        ("a bare end", "end\nsymlink \"{{version}}\""),
        (
            "an end at the stanza's indent",
            "  end\nsymlink \"{{version}}\"",
        ),
        (
            "a nested do block",
            "[1].each do |x|\n  puts x\nend\nsymlink \"{{version}}\"",
        ),
        (
            "a heredoc",
            "write_file \"x.rb\", <<~RUBY\n  def f\n  end\nend\nRUBY\nsymlink \"{{version}}\"",
        ),
    ] {
        let cask = generated([None, Some(body), None, None], true, None);
        let text = super::cask_template::finish_cask_text(&ctx, &log, cask)
            .unwrap_or_else(|e| panic!("{label}: {e:#}"));
        assert!(
            text.contains("    symlink \"{{version}}\"\n  end\n"),
            "{label}:\n{text}"
        );
        let after = generated([None, Some(body), None, None], true, Some("{{version}}"));
        let err = super::cask_template::finish_cask_text(&ctx, &log, after).expect_err(label);
        assert!(
            format!("{err:#}").contains("unrendered template delimiter"),
            "{label}: {err:#}"
        );
    }
}

/// A filter or a function applied to `StagedPath` or `AppDir` fails naming
/// the field, since Homebrew expands the token itself; so does a config
/// value holding a stand-in character, and an alternative name, a
/// dependency cask or formula or a conflicting cask that uses either
/// variable, each of which names a cask or formula and is no path.
#[test]
fn a_changed_or_misplaced_step_token_variable_fails_naming_the_field() {
    for (label, cask, field) in [
        (
            "upper",
            HomebrewCaskConfig {
                caveats: Some("see {{ .AppDir | upper }}".to_string()),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.caveats",
        ),
        (
            "lower",
            HomebrewCaskConfig {
                binaries: Some(vec![anodizer_core::config::HomebrewCaskBinary::Name(
                    "{{ .StagedPath | lower }}/x".to_string(),
                )]),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.binaries[0]",
        ),
        (
            "truncate",
            HomebrewCaskConfig {
                hooks: Some(HomebrewCaskHooks {
                    pre: hook(
                        Some("remove \"{{ .AppDir | truncate(length=3) }}\""),
                        None,
                        None,
                        None,
                    ),
                    post: None,
                }),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.hooks.pre.install_steps",
        ),
        (
            "a stand-in character",
            HomebrewCaskConfig {
                description: Some("odd \u{E000}AppDir\u{E001}".to_string()),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.description",
        ),
        (
            "an alternative name",
            HomebrewCaskConfig {
                alternative_names: Some(vec!["mytool@{{ .AppDir }}".to_string()]),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "alternative_names",
        ),
        (
            "a url using symbol",
            HomebrewCaskConfig {
                url: Some(anodizer_core::config::HomebrewCaskURL {
                    using: Some(":{{ .AppDir }}".to_string()),
                    ..Default::default()
                }),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.url.using",
        ),
        (
            "a livecheck strategy",
            HomebrewCaskConfig {
                livecheck: Some(anodizer_core::config::HomebrewLivecheck {
                    strategy: Some(":{{ .AppDir }}".to_string()),
                    ..Default::default()
                }),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.livecheck.strategy",
        ),
        (
            "a livecheck regex",
            HomebrewCaskConfig {
                livecheck: Some(anodizer_core::config::HomebrewLivecheck {
                    regex: Some("/\"{{ .AppDir }}\"/".to_string()),
                    ..Default::default()
                }),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.livecheck.regex",
        ),
        (
            "a completion shell",
            HomebrewCaskConfig {
                generate_completions_from_executable: Some(
                    anodizer_core::config::HomebrewCaskGeneratedCompletions {
                        executable: Some("mytool".to_string()),
                        shells: Some(vec!["{{ .AppDir }}".to_string()]),
                        ..Default::default()
                    },
                ),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.generate_completions_from_executable.shells[0]",
        ),
        (
            "the description",
            HomebrewCaskConfig {
                description: Some("{{ .AppDir }}".to_string()),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.description",
        ),
        (
            "a dependency cask",
            HomebrewCaskConfig {
                dependencies: Some(vec![
                    anodizer_core::config::HomebrewCaskDependencyEntry {
                        cask: Some("other".to_string()),
                        formula: None,
                    },
                    anodizer_core::config::HomebrewCaskDependencyEntry {
                        cask: Some("{{ .AppDir }}".to_string()),
                        formula: None,
                    },
                ]),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.dependencies[1].cask uses AppDir",
        ),
        (
            "a dependency formula",
            HomebrewCaskConfig {
                dependencies: Some(vec![anodizer_core::config::HomebrewCaskDependencyEntry {
                    cask: None,
                    formula: Some("{{ .StagedPath }}/f".to_string()),
                }]),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.dependencies[0].formula uses StagedPath",
        ),
        (
            "a conflicting cask",
            HomebrewCaskConfig {
                conflicts: Some(vec![anodizer_core::config::HomebrewCaskConflictEntry {
                    cask: Some("{{ .AppDir }}".to_string()),
                    formula: None,
                }]),
                ..cask_with(HomebrewCaskHooks::default())
            },
            "cask.conflicts[0].cask uses AppDir",
        ),
    ] {
        for mode in MODES {
            let crate_ctx = ctx_in(mode, Some(&cask), None);
            let top_ctx = ctx_in(mode, None, Some(&cask));
            let errors = [
                super::render_homebrew_cask_for_crate(
                    &crate_ctx,
                    "mytool",
                    &crate_ctx.logger("publish"),
                )
                .map(|_| ())
                .expect_err(label),
                super::publish_top::render_top_level_cask_entry(
                    &top_ctx,
                    0,
                    &cask,
                    &top_ctx.logger("publish"),
                )
                .map(|_| ())
                .expect_err(label),
            ];
            for err in errors {
                let err = format!("{err:#}");
                assert!(err.contains(field), "{mode:?} {label}: {err}");
            }
        }
    }
}

/// A fully populated cask config with `{{ .AppDir }}`, `{{ .StagedPath }}`
/// and `{{ .ProjectName }}` in every string the cask writes, and the line
/// each renders to. Every key of the config and of each nested section is
/// either set here or listed in [`super::cask_template::NOT_CASK_TEXT`],
/// which [`every_cask_config_key_is_rendered_or_listed`] checks.
fn every_field_cask() -> (HomebrewCaskConfig, Vec<&'static str>) {
    use anodizer_core::config::{
        HomebrewCaskBinary, HomebrewCaskCompletions, HomebrewCaskConflictEntry,
        HomebrewCaskDependencyEntry, HomebrewCaskGeneratedCompletions, HomebrewCaskURL,
        HomebrewCaskUninstall, HomebrewLivecheck,
    };
    let list = |items: &[&str]| Some(items.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let removal = |kind: &str| HomebrewCaskUninstall {
        launchctl: list(&[&format!("{kind}.launchctl.{{{{ .ProjectName }}}}")]),
        quit: list(&[&format!("{kind}.quit.{{{{ .ProjectName }}}}")]),
        login_item: list(&[&format!("{kind} login {{{{ .ProjectName }}}}")]),
        delete: list(&[&format!("{{{{ .AppDir }}}}/{kind}-delete")]),
        trash: list(&[&format!("{{{{ .StagedPath }}}}/{kind}-trash")]),
    };
    let cask = HomebrewCaskConfig {
        name: Some("mytool".to_string()),
        alternative_names: list(&["{{ .ProjectName }}-alias"]),
        url: Some(HomebrewCaskURL {
            template: Some(
                "https://e.com/{{ .Tag }}/{{ .ArtifactName }}?d={{ .AppDir }}".to_string(),
            ),
            using: Some(":{{ .ProjectName }}".to_string()),
            cookies: Some(
                [(
                    "c-{{ .ProjectName }}".to_string(),
                    "{{ .AppDir }}".to_string(),
                )]
                .into(),
            ),
            referer: Some("https://r.example/{{ .ProjectName }}".to_string()),
            headers: list(&["X-Dir: {{ .StagedPath }}"]),
            user_agent: Some("{{ .ProjectName }}-agent".to_string()),
            data: Some(
                [(
                    "d-{{ .ProjectName }}".to_string(),
                    "{{ .StagedPath }}".to_string(),
                )]
                .into(),
            ),
            ..Default::default()
        }),
        url_template: Some(
            "https://e.com/{{ .Tag }}/{{ .ArtifactName }}?d={{ .AppDir }}".to_string(),
        ),
        app: Some("{{ .ProjectName }}.app".to_string()),
        binaries: Some(vec![HomebrewCaskBinary::WithTarget {
            name: "{{ .AppDir }}/{{ .ProjectName }}.app/bin/x".to_string(),
            target: Some("{{ .ProjectName }}-t".to_string()),
        }]),
        description: Some("Lives in {{ .ProjectName }}".to_string()),
        homepage: Some("https://h.example/{{ .ProjectName }}".to_string()),
        caveats: Some("Installed in {{ .AppDir }}/{{ .ProjectName }}.app".to_string()),
        custom_block: Some(
            "uninstall_postflight_steps do\n  remove \"{{ .StagedPath }}/custom\"\nend".to_string(),
        ),
        service: Some("{{ .ProjectName }}.service".to_string()),
        livecheck: Some(HomebrewLivecheck {
            skip: Some(false),
            skip_reason: Some("unused {{ .ProjectName }}".to_string()),
            strategy: Some(":{{ .ProjectName }}".to_string()),
            url: Some("https://l.example/{{ .ProjectName }}".to_string()),
            regex: Some("/{{ .ProjectName }}-v?(\\d+)/i".to_string()),
        }),
        manpages: list(&["man/{{ .ProjectName }}.1"]),
        completions: Some(HomebrewCaskCompletions {
            bash: Some("{{ .StagedPath }}/c.bash".to_string()),
            zsh: Some("{{ .StagedPath }}/c.zsh".to_string()),
            fish: Some("{{ .StagedPath }}/c.fish".to_string()),
        }),
        generate_completions_from_executable: Some(HomebrewCaskGeneratedCompletions {
            executable: Some("{{ .StagedPath }}/{{ .ProjectName }}".to_string()),
            args: list(&["completion-{{ .ProjectName }}"]),
            base_name: Some("{{ .ProjectName }}".to_string()),
            shell_parameter_format: Some("{{ \"cobra\" }}".to_string()),
            shells: list(&["{{ \"bash\" }}"]),
        }),
        dependencies: Some(vec![
            HomebrewCaskDependencyEntry {
                cask: Some("{{ .ProjectName }}-dep".to_string()),
                formula: None,
            },
            HomebrewCaskDependencyEntry {
                cask: None,
                formula: Some("{{ .ProjectName }}-f".to_string()),
            },
        ]),
        conflicts: Some(vec![
            HomebrewCaskConflictEntry {
                cask: Some("{{ .ProjectName }}-old".to_string()),
                formula: None,
            },
            HomebrewCaskConflictEntry {
                cask: None,
                formula: Some("{{ .ProjectName }}-oldf".to_string()),
            },
        ]),
        depends_on_macos: Some(true),
        retain_on_rollback: Some(false),
        hooks: Some(HomebrewCaskHooks {
            pre: hook(
                None,
                Some("system_command \"#{staged_path}/{{ .ProjectName }}-pre\""),
                Some("remove \"{{ .AppDir }}/pre.app\""),
                None,
            ),
            post: hook(
                Some("run \"{{ .StagedPath }}/post\""),
                Some("system_command \"{{ .ProjectName }}-beside-steps\""),
                None,
                Some("system_command \"#{appdir}/{{ .ProjectName }}-post-uninstall\""),
            ),
        }),
        uninstall: Some(removal("uninstall")),
        zap: Some(removal("zap")),
        ..Default::default()
    };
    let want = vec![
        "?d=#{appdir}\"",
        "using:      :mytool,",
        "\"c-mytool\" => appdir.to_s,",
        "referer:    \"https://r.example/mytool\",",
        "header:     [\"X-Dir: #{staged_path}\"],",
        "user_agent: \"mytool-agent\",",
        "\"d-mytool\" => staged_path.to_s,",
        "  name \"mytool-alias\"\n",
        "  desc \"Lives in mytool\"\n",
        "  homepage \"https://h.example/mytool\"\n",
        "    url \"https://l.example/mytool\"\n    strategy :mytool\n    regex(/mytool-v?(\\d+)/i)\n",
        "  conflicts_with cask: \"mytool-old\"\n",
        "  depends_on cask: \"mytool-dep\"\n  depends_on formula: \"mytool-f\"\n",
        "  app \"mytool.app\"\n",
        "  binary \"#{appdir}/mytool.app/bin/x\", target: \"mytool-t\"\n",
        "  manpage \"man/mytool.1\"\n",
        "  bash_completion \"#{staged_path}/c.bash\"\n",
        "  zsh_completion \"#{staged_path}/c.zsh\"\n",
        "  fish_completion \"#{staged_path}/c.fish\"\n",
        "  generate_completions_from_executable \"#{staged_path}/mytool\", \"completion-mytool\",\n",
        "base_name:              \"mytool\",",
        "shell_parameter_format: :cobra,",
        "shells:                 [:bash]",
        "  service \"mytool.service\"\n",
        "  preflight do\n    system_command \"#{staged_path}/mytool-pre\"\n  end\n",
        "  postflight_steps do\n    run \"{{staged_path}}/post\"\n  end\n",
        "  uninstall_preflight_steps do\n    remove \"{{appdir}}/pre.app\"\n  end\n",
        "  uninstall_postflight do\n    system_command \"#{appdir}/mytool-post-uninstall\"\n  end\n",
        "  uninstall launchctl:  \"uninstall.launchctl.mytool\",\n            quit:       \"uninstall.quit.mytool\",\n            login_item: \"uninstall login mytool\",\n            delete:     \"#{appdir}/uninstall-delete\",\n            trash:      \"#{staged_path}/uninstall-trash\"\n",
        "  zap launchctl:  \"zap.launchctl.mytool\",\n      quit:       \"zap.quit.mytool\",\n      login_item: \"zap login mytool\",\n      delete:     \"#{appdir}/zap-delete\",\n      trash:      \"#{staged_path}/zap-trash\"\n",
        "    Installed in #{appdir}/mytool.app\n",
        "  uninstall_postflight_steps do\n    remove \"{{staged_path}}/custom\"\n  end\n",
    ];
    (cask, want)
}

/// [`every_field_cask`] rendered as a single-crate crate cask, for the
/// `brew style` check.
pub(super) fn every_field_crate_cask() -> String {
    let (cask, _) = every_field_cask();
    let ctx = ctx_in(Mode::SingleCrate, Some(&cask), None);
    super::render_homebrew_cask_for_crate(&ctx, "mytool", &ctx.logger("publish"))
        .expect("every-field cask renders")
        .expect("crate cask configured")
        .content
}

/// `StagedPath` and `AppDir` render in every templated cask field that
/// writes a string: the url and its options, the names and homepage, the
/// livecheck url, the relations, every artifact stanza, the steps hooks,
/// uninstall, zap, caveats and a steps stanza in the custom block. The
/// description, the url `using`, the livecheck strategy and regex and the
/// completion shells take the other variables. The deprecated hook
/// bodies render the other variables beside a `#{…}` the user wrote. Each
/// field is rendered on the crate cask and the top-level cask in every
/// mode, and passes the guard on a live release with no stand-in left
/// behind.
#[test]
fn every_templated_cask_field_can_use_staged_path_and_app_dir() {
    let (cask, want) = every_field_cask();
    for mode in MODES {
        let crate_ctx = ctx_in(mode, Some(&cask), None);
        let top_ctx = ctx_in(mode, None, Some(&cask));
        let crate_cask = super::render_homebrew_cask_for_crate(
            &crate_ctx,
            "mytool",
            &crate_ctx.logger("publish"),
        )
        .unwrap_or_else(|e| panic!("{mode:?}: crate cask render failed: {e:#}"))
        .expect("crate cask configured")
        .content;
        let top_cask = super::publish_top::render_top_level_cask_entry(
            &top_ctx,
            0,
            &cask,
            &top_ctx.logger("publish"),
        )
        .unwrap_or_else(|e| panic!("{mode:?}: top-level cask render failed: {e:#}"))
        .expect("top-level cask applies")
        .content;
        for (label, text) in [("crate cask", crate_cask), ("top-level cask", top_cask)] {
            for want in &want {
                assert!(text.contains(want), "{mode:?} {label}: {want}\n{text}");
            }
            assert!(!text.contains("beside-steps"), "{mode:?} {label}:\n{text}");
            assert!(
                !text.contains('\u{E000}') && !text.contains('\u{E001}') && !text.contains("{{ "),
                "{mode:?} {label}: a stand-in or a template was left in the cask\n{text}"
            );
        }
    }
}

/// Every key of the cask config, and of each of its nested sections, is
/// either set by [`every_field_cask`], so the field's rendering is asserted,
/// or named in [`super::cask_template::NOT_CASK_TEXT`]. A field added to the
/// config fails here until it is one or the other, and every listed path
/// names a real key.
#[test]
fn every_cask_config_key_is_rendered_or_listed() {
    use anodizer_core::config::{
        HomebrewCaskCompletions, HomebrewCaskConflictEntry, HomebrewCaskDependencyEntry,
        HomebrewCaskGeneratedCompletions, HomebrewCaskHook, HomebrewCaskURL, HomebrewCaskUninstall,
        HomebrewLivecheck,
    };
    use serde_json::{Value, to_value};
    fn keys(section: Value) -> Vec<String> {
        match section {
            Value::Object(map) => map.into_iter().map(|(k, _)| k).collect(),
            other => panic!("not a section: {other}"),
        }
    }
    let (cask, _) = every_field_cask();
    let set = to_value(&cask).expect("serialize");
    // Each section with the paths its keys are listed under and the JSON
    // pointers of the values that may set them: a hook key is set on either
    // hook, a dependency or conflict key on either entry.
    let sections: [(&str, &[&str], Vec<String>); 10] = [
        (
            "",
            &[""],
            keys(to_value(HomebrewCaskConfig::default()).unwrap()),
        ),
        (
            "url",
            &["/url"],
            keys(to_value(HomebrewCaskURL::default()).unwrap()),
        ),
        (
            "uninstall",
            &["/uninstall"],
            keys(to_value(HomebrewCaskUninstall::default()).unwrap()),
        ),
        (
            "zap",
            &["/zap"],
            keys(to_value(HomebrewCaskUninstall::default()).unwrap()),
        ),
        (
            "hooks",
            &["/hooks/pre", "/hooks/post"],
            keys(to_value(HomebrewCaskHook::default()).unwrap()),
        ),
        (
            "completions",
            &["/completions"],
            keys(to_value(HomebrewCaskCompletions::default()).unwrap()),
        ),
        (
            "generate_completions_from_executable",
            &["/generate_completions_from_executable"],
            keys(to_value(HomebrewCaskGeneratedCompletions::default()).unwrap()),
        ),
        (
            "livecheck",
            &["/livecheck"],
            keys(to_value(HomebrewLivecheck::default()).unwrap()),
        ),
        (
            "dependencies",
            &["/dependencies/0", "/dependencies/1"],
            keys(to_value(HomebrewCaskDependencyEntry::default()).unwrap()),
        ),
        (
            "conflicts",
            &["/conflicts/0", "/conflicts/1"],
            keys(to_value(HomebrewCaskConflictEntry::default()).unwrap()),
        ),
    ];
    let mut missing = Vec::new();
    let mut real = Vec::new();
    for (section, pointers, names) in sections {
        for key in names {
            let path = if section.is_empty() {
                key.clone()
            } else {
                format!("{section}.{key}")
            };
            let set_somewhere = pointers.iter().any(|pointer| {
                set.pointer(&format!("{pointer}/{key}"))
                    .is_some_and(|value| !value.is_null())
            });
            if !set_somewhere && !super::cask_template::NOT_CASK_TEXT.contains(&path.as_str()) {
                missing.push(path.clone());
            }
            real.push(path);
        }
    }
    assert!(
        missing.is_empty(),
        "cask config keys neither set in every_field_cask nor listed in NOT_CASK_TEXT: {missing:?}"
    );
    for listed in super::cask_template::NOT_CASK_TEXT {
        assert!(
            real.iter().any(|path| path == listed),
            "NOT_CASK_TEXT names no config key: {listed}"
        );
    }
}
