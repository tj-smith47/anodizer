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

/// The deprecated raw Ruby bodies keep the old stanzas, rendered through the
/// template engine with the same two variables, and Ruby's own `#{…}`
/// interpolation passes through untouched.
#[test]
fn legacy_hooks_keep_the_old_stanzas_and_are_rendered() {
    let hooks = HomebrewCaskHooks {
        pre: hook(
            None,
            Some("system_command \"/usr/bin/true\", args: [\"{{ .Version }}\"]"),
            None,
            Some("system_command \"/bin/rm\", args: [\"{{ .AppDir }}/x\"]"),
        ),
        post: hook(
            None,
            Some(
                "system_command \"/usr/bin/xattr\", args: [\"#{staged_path}/{{ .ProjectName }}\"]",
            ),
            None,
            Some("system_command \"/bin/echo\", args: [\"{{ .StagedPath }}\"]"),
        ),
    };
    let want = "  preflight do
    system_command \"/usr/bin/true\", args: [\"1.2.3\"]
  end

  postflight do
    system_command \"/usr/bin/xattr\", args: [\"#{staged_path}/mytool\"]
  end

  uninstall_preflight do
    system_command \"/bin/rm\", args: [\"{{appdir}}/x\"]
  end

  uninstall_postflight do
    system_command \"/bin/echo\", args: [\"{{staged_path}}\"]
  end
";
    for mode in MODES {
        for (label, cask) in render_both(mode, &hooks) {
            assert!(cask.contains(want), "{label}:\n{cask}");
            assert!(!cask.contains("_steps do"), "{label}:\n{cask}");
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

/// The cask guard lets Homebrew's install steps tokens through and still
/// fails a template the engine left unrendered.
#[test]
fn the_cask_guard_passes_homebrew_tokens_and_fails_a_leaked_template() {
    let ctx = ctx_in(Mode::SingleCrate, None, None);
    let log = ctx.logger("publish");
    super::cask_template::finish_cask_text(
        &ctx,
        &log,
        "  postflight_steps do\n    on_macos do\n      run \"{{staged_path}}/x\"\n    end\n    run \"{{appdir}}\", args: [\"{{version.major}}\", \"{{HOMEBREW_PREFIX}}\"]\n  end\n\n  uninstall_preflight_steps do\n    remove \"{{appdir}}/x.app\"\n  end\n"
            .to_string(),
    )
    .expect("Homebrew tokens are cask text inside a steps stanza");
    for leaked in [
        "{{ .Tag }}",
        "{{Tag}}",
        "{{ staged_path }}",
        "{{ \"{{version}}\" }}",
    ] {
        let err = super::cask_template::finish_cask_text(&ctx, &log, format!("url \"{leaked}\"\n"))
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
    for text in [
        "  url \"https://e.com/{{version}}/x.tgz\"\n",
        "  caveats <<~EOS\n    see {{appdir}}\n  EOS\n",
        "  def helper\n    \"{{staged_path}}\"\n  end\n",
        "  postflight do\n    system_command \"{{staged_path}}/x\"\n  end\n",
        "  postflight_steps do\n    run \"{{staged_path}}/x\"\n  end\n  caveats <<~EOS\n    {{version}}\n  EOS\n",
        "  postflight_steps do\n    run \"{{project_name}}\"\n  end\n",
    ] {
        let err =
            super::cask_template::finish_cask_text(&ctx, &log, text.to_string()).expect_err(text);
        assert!(
            format!("{err:#}").contains("homebrew cask: unrendered template delimiter"),
            "{text}: {err:#}"
        );
    }
}

/// `StagedPath` and `AppDir` render in every templated cask field, not only
/// in a hook body, on the crate cask and the top-level cask in every mode,
/// and pass the guard on a live release.
#[test]
fn every_templated_cask_field_can_use_staged_path_and_app_dir() {
    use anodizer_core::config::HomebrewCaskURL;
    let cask = HomebrewCaskConfig {
        caveats: Some("Installed in {{ .AppDir }}/{{ .ProjectName }}.app".to_string()),
        custom_block: Some("STAGED = \"{{ .StagedPath }}\".freeze".to_string()),
        description: Some("Lives in {{ .AppDir }}".to_string()),
        url_template: Some(
            "https://e.com/{{ .Tag }}/{{ .ArtifactName }}?d={{ .AppDir }}".to_string(),
        ),
        url: Some(HomebrewCaskURL {
            template: Some(
                "https://e.com/{{ .Tag }}/{{ .ArtifactName }}?d={{ .AppDir }}".to_string(),
            ),
            ..Default::default()
        }),
        ..cask_with(HomebrewCaskHooks::default())
    };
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
            for want in [
                "    Installed in {{appdir}}/mytool.app\n",
                "  STAGED = \"{{staged_path}}\".freeze\n",
                "  desc \"Lives in {{appdir}}\"\n",
                "?d={{appdir}}\"",
            ] {
                assert!(text.contains(want), "{mode:?} {label}: {want}\n{text}");
            }
            assert!(
                !text.contains('\u{E000}') && !text.contains('\u{E001}'),
                "{mode:?} {label}: a stand-in was left in the cask\n{text}"
            );
        }
    }
}
