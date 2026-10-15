//! The variables a cask's templated fields render against, the cask's
//! lifecycle hooks, and the check a finished cask passes before it is
//! written: Homebrew's install steps tokens (`{{staged_path}}`, `{{appdir}}`,
//! …) share the template engine's `{{ }}` delimiters.
use anodizer_core::config::HomebrewCaskHooks;
use anodizer_core::context::Context;
use anodizer_core::template::TemplateVars;
use anyhow::Result;

use super::cask::{CaskFlight, STANZA_INDENT, non_blank};

/// A hook body after rendering, owned by the builder that lends it to
/// [`super::cask::CaskParams`] through [`RenderedCaskHook::flight`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RenderedCaskHook {
    body: String,
    steps: bool,
}

impl RenderedCaskHook {
    pub(super) fn flight(&self) -> CaskFlight<'_> {
        CaskFlight {
            body: &self.body,
            steps: self.steps,
        }
    }
}

/// The four hooks of a cask in stanza order: `preflight`, `postflight`,
/// `uninstall_preflight`, `uninstall_postflight`.
pub(super) type RenderedCaskHooks = [Option<RenderedCaskHook>; 4];

/// Homebrew's install steps tokens, offered to every templated cask field as
/// template variables. Homebrew writes them with the same `{{ }}` delimiters
/// the template engine reads, so without these a field would have to quote
/// each one as `{{ "{{staged_path}}" }}`.
pub(super) const CASK_STEP_TOKENS: [(&str, &str); 2] =
    [("StagedPath", "{{staged_path}}"), ("AppDir", "{{appdir}}")];

/// The variables every templated cask field renders against: the context's
/// variables with [`CASK_STEP_TOKENS`] on top.
///
/// Each token variable renders to a stand-in (see [`stand_in`]) and
/// [`finish_cask_text`] writes the token in its place once the residual
/// delimiter guard has passed, so the guard can tell a token a template
/// produced, which is valid in any field, from a `{{…}}` that escaped
/// rendering.
pub(super) fn cask_template_vars(ctx: &Context) -> TemplateVars {
    let mut vars = ctx.template_vars().clone();
    for (name, _) in CASK_STEP_TOKENS {
        vars.set(name, &stand_in(name));
    }
    vars
}

/// The text the token variable `name` renders to until [`finish_cask_text`]
/// replaces it: the name between two private-use characters, which no config
/// value or cask stanza holds and no escaping step rewrites.
fn stand_in(name: &str) -> String {
    format!("\u{E000}{name}\u{E001}")
}

/// Render one cask field against `vars` (see [`cask_template_vars`]): a
/// failure is an error on a strict render and a warning with the raw value
/// kept otherwise.
pub(super) fn render_cask_field(
    ctx: &Context,
    vars: &TemplateVars,
    log: &anodizer_core::log::StageLogger,
    field: &str,
    raw: &str,
) -> Result<String> {
    crate::util::render_or_warn_with_vars(vars, log, field, raw, ctx.render_is_strict())
}

/// Pick and render the four hooks of a cask.
///
/// Per hook, a non-blank `*_steps` body is written under the `_steps`
/// stanza, else the deprecated raw Ruby body under the old stanza. Every
/// body is rendered against `vars`, and a deprecated body is rendered even
/// when its `_steps` sibling is the one written, so a broken template in it
/// still fails.
pub(super) fn render_cask_hooks(
    ctx: &Context,
    vars: &TemplateVars,
    log: &anodizer_core::log::StageLogger,
    hooks: Option<&HomebrewCaskHooks>,
) -> Result<RenderedCaskHooks> {
    let render = |field: &str, raw: &str| render_cask_field(ctx, vars, log, field, raw);
    let pre = hooks.and_then(|h| h.pre.as_ref());
    let post = hooks.and_then(|h| h.post.as_ref());
    let slots: [(&str, Option<&str>, Option<&str>); 4] = [
        (
            "pre.install",
            pre.and_then(|h| h.install_steps.as_deref()),
            pre.and_then(|h| h.install.as_deref()),
        ),
        (
            "post.install",
            post.and_then(|h| h.install_steps.as_deref()),
            post.and_then(|h| h.install.as_deref()),
        ),
        (
            "pre.uninstall",
            pre.and_then(|h| h.uninstall_steps.as_deref()),
            pre.and_then(|h| h.uninstall.as_deref()),
        ),
        (
            "post.uninstall",
            post.and_then(|h| h.uninstall_steps.as_deref()),
            post.and_then(|h| h.uninstall.as_deref()),
        ),
    ];
    let mut out: RenderedCaskHooks = Default::default();
    for (slot, (field, steps, legacy)) in out.iter_mut().zip(slots) {
        let legacy = legacy
            .map(|raw| render(&format!("cask.hooks.{field}"), raw))
            .transpose()?;
        *slot = match non_blank(steps) {
            Some(raw) => Some(RenderedCaskHook {
                body: render(&format!("cask.hooks.{field}_steps"), raw)?,
                steps: true,
            }),
            None => legacy.map(|body| RenderedCaskHook { body, steps: false }),
        };
    }
    Ok(out)
}

/// The stanzas written in Homebrew's install steps form, the only part of a
/// cask where Homebrew expands its `{{token}}` placeholders.
const STEP_STANZAS: [&str; 4] = [
    "preflight_steps",
    "postflight_steps",
    "uninstall_preflight_steps",
    "uninstall_postflight_steps",
];

/// The placeholders Homebrew expands in an install steps body: the names
/// `template_token_value` and `CONTENT_PATH_TOKENS` handle in Homebrew's
/// `install_steps.rb`. Homebrew leaves any other `{{…}}` as written.
const HOMEBREW_STEP_TOKENS: [&str; 31] = [
    "HOMEBREW_BREW_FILE",
    "HOMEBREW_CELLAR",
    "HOMEBREW_PREFIX",
    "formula_name",
    "name",
    "arch",
    "token",
    "user",
    "version",
    "version.major",
    "version.major_minor",
    "prefix",
    "opt_prefix",
    "bin",
    "sbin",
    "lib",
    "libexec",
    "share",
    "pkgshare",
    "var",
    "etc",
    "pkgetc",
    "staged_path",
    "appdir",
    "caskroom_path",
    "temp",
    "rack",
    "bash_completion",
    "zsh_completion",
    "fish_completion",
    "pwsh_completion",
];

/// Finish a generated cask: run the residual-delimiter guard, then write
/// each [`CASK_STEP_TOKENS`] token where its variable was rendered.
///
/// The guard sees a token variable's stand-in, which carries no delimiter,
/// so `{{ .AppDir }}` may be used in any templated field. A `{{…}}` written
/// literally (`{{ "{{version}}" }}` or a `{% raw %}` span) passes only when
/// it is one of Homebrew's own placeholders ([`HOMEBREW_STEP_TOKENS`])
/// inside an install steps stanza, the one place Homebrew expands it.
/// Anywhere else, and for any other name, it fails the guard.
pub(super) fn finish_cask_text(
    ctx: &Context,
    log: &anodizer_core::log::StageLogger,
    text: String,
) -> Result<String> {
    crate::util::guard_no_unrendered(ctx, log, "homebrew cask", &without_step_tokens(&text))?;
    Ok(CASK_STEP_TOKENS.iter().fold(text, |text, (name, token)| {
        text.replace(&stand_in(name), token)
    }))
}

/// `text` with every Homebrew placeholder inside an install steps stanza
/// removed. A stanza opens on its `  <name> do` line and closes on the next
/// line that is exactly `  end`; its body is indented deeper, so a nested
/// `end` never closes it.
fn without_step_tokens(text: &str) -> String {
    static TOKEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        anodizer_core::util::static_regex(r"\{\{([A-Za-z_][\w.]*)\}\}")
    });
    let mut out = String::with_capacity(text.len());
    let mut in_steps = false;
    for line in text.split_inclusive('\n') {
        let bare = line.trim_end();
        if in_steps && bare != format!("{STANZA_INDENT}end") {
            out.push_str(&TOKEN.replace_all(line, |caps: &regex::Captures<'_>| {
                if HOMEBREW_STEP_TOKENS.contains(&&caps[1]) {
                    String::new()
                } else {
                    caps[0].to_string()
                }
            }));
            continue;
        }
        in_steps = !in_steps
            && STEP_STANZAS
                .iter()
                .any(|stanza| bare == format!("{STANZA_INDENT}{stanza} do"));
        out.push_str(line);
    }
    out
}
