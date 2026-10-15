//! The variables a cask's templated fields render against, the cask's
//! lifecycle hooks, and the check a finished cask passes before it is
//! written: Homebrew's install steps tokens (`{{staged_path}}`, `{{appdir}}`,
//! …) share the template engine's `{{ }}` delimiters.
use anodizer_core::config::{HomebrewCaskConfig, HomebrewCaskHooks};
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anodizer_core::template::TemplateVars;
use anyhow::{Context as _, Result, bail};
use std::ops::Range;

use super::cask::{CaskFlight, GeneratedCask, non_blank};

/// Homebrew's install steps tokens, offered to every templated cask field as
/// template variables. Homebrew writes them with the same `{{ }}` delimiters
/// the template engine reads, so without these a field would have to quote
/// each one as `{{ "{{staged_path}}" }}`.
pub(super) const CASK_STEP_TOKENS: [(&str, &str); 2] =
    [("StagedPath", "{{staged_path}}"), ("AppDir", "{{appdir}}")];

/// The private-use characters a token variable's stand-in opens and closes
/// with. No config value may hold them.
const STAND_IN_MARKS: [char; 2] = ['\u{E000}', '\u{E001}'];

/// The variables every templated cask field renders against: the context's
/// variables with [`CASK_STEP_TOKENS`] on top.
///
/// Each token variable renders to a stand-in (see [`stand_in`]) and
/// [`finish_cask_text`] writes the token in its place once the residual
/// delimiter guard has passed, so the guard can tell a token a template
/// produced, which is valid in any field, from a `{{…}}` that escaped
/// rendering. A second variable set binds each token variable to a
/// different stand-in, so [`CaskVars::render_with`] can tell when a filter
/// or a function changed one.
pub(super) struct CaskVars {
    vars: TemplateVars,
    probe: TemplateVars,
}

/// Build the [`CaskVars`] of `ctx`.
pub(super) fn cask_template_vars(ctx: &Context) -> CaskVars {
    let mut vars = ctx.template_vars().clone();
    let mut probe = vars.clone();
    for (name, _) in CASK_STEP_TOKENS {
        vars.set(name, &stand_in(name));
        probe.set(name, &probe_stand_in(name));
    }
    CaskVars { vars, probe }
}

/// The text the token variable `name` renders to until [`finish_cask_text`]
/// replaces it: the name between two private-use characters, which no config
/// value or cask stanza holds and no escaping step rewrites.
fn stand_in(name: &str) -> String {
    format!("{}{name}{}", STAND_IN_MARKS[0], STAND_IN_MARKS[1])
}

/// The probe set's stand-in for `name`, of a different length and spelling
/// from [`stand_in`], so any filter or function applied to it answers
/// differently.
fn probe_stand_in(name: &str) -> String {
    format!("{}{name}{name}{}", STAND_IN_MARKS[0], STAND_IN_MARKS[1])
}

/// `text` with each stand-in `spell` produces replaced by its Homebrew token.
fn with_tokens(text: &str, spell: fn(&str) -> String) -> String {
    CASK_STEP_TOKENS
        .iter()
        .fold(text.to_string(), |text, (name, token)| {
            text.replace(&spell(name), token)
        })
}

/// Fail when `text`, the value of `field`, holds a stand-in character.
pub(super) fn refuse_stand_in_marks(field: &str, text: &str) -> Result<()> {
    if text.contains(STAND_IN_MARKS) {
        bail!(
            "homebrew cask: {field} holds U+E000 or U+E001, the private-use characters \
             anodizer reserves for the StagedPath and AppDir variables; remove them"
        );
    }
    Ok(())
}

impl CaskVars {
    /// Render `raw`, the value of `field`, through `render` against the cask
    /// variables.
    ///
    /// When `raw` names a token variable and renders, it is rendered once
    /// more against the probe set. Homebrew expands the token itself at
    /// install time, so the variable must reach the cask unchanged: a filter
    /// or a function applied to it (`{{ .AppDir | upper }}`, `| lower`,
    /// `| truncate`) makes the two renders disagree or leaves a stand-in
    /// character behind, and both fail naming `field`. A value that already
    /// holds a stand-in character fails as well.
    pub(super) fn render_with(
        &self,
        field: &str,
        raw: &str,
        render: impl Fn(&TemplateVars) -> Result<String>,
    ) -> Result<String> {
        refuse_stand_in_marks(field, raw)?;
        let out = render(&self.vars)?;
        if out == raw || !CASK_STEP_TOKENS.iter().any(|(name, _)| raw.contains(name)) {
            return Ok(out);
        }
        let finished = with_tokens(&out, stand_in);
        let changed = with_tokens(&render(&self.probe)?, probe_stand_in) != finished;
        if changed || finished.contains(STAND_IN_MARKS) {
            bail!(
                "homebrew cask: {field} template {raw:?} changes StagedPath or AppDir; \
                 they stand for Homebrew's own staged_path and appdir, \
                 which Homebrew expands at install time, so write the variable without a \
                 filter or a function"
            );
        }
        Ok(out)
    }

    /// Render one cask field (see [`Self::render_with`]): a template that
    /// does not render is an error on a strict render and a warning with the
    /// raw value kept otherwise.
    pub(super) fn render_field(
        &self,
        ctx: &Context,
        log: &StageLogger,
        field: &str,
        raw: &str,
    ) -> Result<String> {
        self.render_with(field, raw, |vars| {
            crate::util::render_or_warn_with_vars(vars, log, field, raw, ctx.render_is_strict())
        })
    }
}

/// A cask's `name:` rendered against the context's variables. It is the
/// display name of the `name` stanza, and [`super::cask::cask_name_for`] of
/// it is the cask token and file name, so it is a name and offers no token
/// variable.
pub(crate) fn rendered_cask_name(
    ctx: &Context,
    log: &StageLogger,
    field: &str,
    raw: &str,
) -> Result<String> {
    let name = crate::util::render_or_warn(ctx, log, field, raw)?;
    refuse_stand_in_marks(field, &name)?;
    Ok(name)
}

/// The paths of the cask config values that are not cask text rendered by
/// [`render_cask_config`]:
///
/// - `name` and `alternative_names` are cask tokens and file names, rendered
///   against the context's variables ([`rendered_cask_name`],
///   [`super::cask::render_alternative_names`]);
/// - `url_template` and `url.template` are rendered once per download with
///   that artifact's variables;
/// - `repository`, `commit_author`, `commit_msg_template` and `directory`
///   are rendered by the tap push;
/// - `skip_upload`, `update_existing_pr` and `if` are gates, read before the
///   cask is built;
/// - `ids` selects artifacts, `license` and the deprecated `url.verified`
///   are not written to a cask.
pub(super) const NOT_CASK_TEXT: [&str; 14] = [
    "name",
    "alternative_names",
    "url_template",
    "url.template",
    "repository",
    "commit_author",
    "commit_msg_template",
    "directory",
    "skip_upload",
    "update_existing_pr",
    "if",
    "ids",
    "license",
    "url.verified",
];

/// `cfg` with every string it writes into the cask rendered through
/// [`CaskVars::render_field`]: each string value, list entry and map key
/// outside [`NOT_CASK_TEXT`], named by its path (`cask.zap.trash[0]`). A
/// field added to the config is rendered here without a change to this
/// function. Every hook body is rendered, the deprecated one beside a
/// `*_steps` sibling included, so a broken template in it still fails.
pub(super) fn render_cask_config(
    ctx: &Context,
    vars: &CaskVars,
    log: &StageLogger,
    cfg: &HomebrewCaskConfig,
) -> Result<HomebrewCaskConfig> {
    let mut value = serde_json::to_value(cfg).context("homebrew cask: read the cask config")?;
    render_strings(&mut value, "", &mut |path, raw| {
        let field = format!("cask.{path}");
        let out = vars.render_field(ctx, log, &field, raw)?;
        refuse_token_where_it_has_no_meaning(path, &field, &out)?;
        Ok(out)
    })?;
    let mut rendered: HomebrewCaskConfig =
        serde_json::from_value(value).context("homebrew cask: rebuild the rendered cask config")?;
    rendered.legacy_binary.clone_from(&cfg.legacy_binary);
    rendered.legacy_manpage.clone_from(&cfg.legacy_manpage);
    Ok(rendered)
}

/// The cask config fields written into the cask as Ruby code, with what
/// Ruby reads there: `url.using` and `livecheck.strategy` are a symbol or a
/// class name, each `shells` entry of `generate_completions_from_executable`
/// is a symbol, and `livecheck.regex` is a regex literal.
const RUBY_CODE_FIELDS: [(&str, &str); 4] = [
    ("url.using", "a symbol or a class name"),
    ("livecheck.strategy", "a symbol"),
    ("livecheck.regex", "a regex literal"),
    ("generate_completions_from_executable.shells", "a symbol"),
];

/// The cask config fields Homebrew reads as prose: `description`, written
/// as `desc`, which `brew style` (`Cask/Desc`) requires to be a plain
/// string. The display `name` and the `alternative_names` are names and
/// offer no token variable (see [`NOT_CASK_TEXT`]).
const PROSE_FIELDS: [&str; 1] = ["description"];

/// The cask config fields that name another cask or formula, written as
/// `depends_on cask: "…"`, `depends_on formula: "…"` and
/// `conflicts_with cask: "…"`: Homebrew looks each up by name at install
/// time.
const NAME_FIELDS: [&str; 3] = [
    "dependencies.cask",
    "dependencies.formula",
    "conflicts.cask",
];

/// Fail when `out`, the rendered value of the config path `path` (named
/// `field` in the error), holds a StagedPath or AppDir variable in a field
/// where Homebrew gives it no meaning: one written as Ruby code
/// ([`RUBY_CODE_FIELDS`]), read as prose ([`PROSE_FIELDS`]) or naming
/// another cask or formula ([`NAME_FIELDS`]).
fn refuse_token_where_it_has_no_meaning(path: &str, field: &str, out: &str) -> Result<()> {
    let Some(name) = CASK_STEP_TOKENS
        .iter()
        .map(|(name, _)| *name)
        .find(|name| out.contains(&stand_in(name)))
    else {
        return Ok(());
    };
    // `dependencies[0].cask` and `shells[1]` are looked up without their
    // list indexes.
    let mut base = String::with_capacity(path.len());
    let mut in_index = false;
    for c in path.chars() {
        match c {
            '[' => in_index = true,
            ']' => in_index = false,
            _ if !in_index => base.push(c),
            _ => {}
        }
    }
    let base = base.as_str();
    if let Some((_, what)) = RUBY_CODE_FIELDS.iter().find(|(code, _)| *code == base) {
        bail!(
            "homebrew cask: {field} uses {name}, but the cask writes {field} as Ruby code \
             ({what}), where a staged path or an app directory has no meaning; give it a \
             literal value"
        );
    }
    if PROSE_FIELDS.contains(&base) {
        bail!(
            "homebrew cask: {field} uses {name}, but {field} is the cask's desc, a plain \
             description that brew style requires to be a string with no Ruby in it; \
             describe the app in words, and put an install path in caveats"
        );
    }
    if NAME_FIELDS.contains(&base) {
        bail!(
            "homebrew cask: {field} uses {name}, but {field} names a cask or formula \
             Homebrew looks up by name when the cask is installed, where a staged path or \
             an app directory has no meaning; give the name"
        );
    }
    Ok(())
}

/// Render every string under `value`, whose config path is `path`, except
/// under a path in [`NOT_CASK_TEXT`].
fn render_strings(
    value: &mut serde_json::Value,
    path: &str,
    render: &mut impl FnMut(&str, &str) -> Result<String>,
) -> Result<()> {
    use serde_json::Value;
    if NOT_CASK_TEXT.contains(&path) {
        return Ok(());
    }
    match value {
        Value::String(text) => *text = render(path, text)?,
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                render_strings(item, &format!("{path}[{index}]"), render)?;
            }
        }
        Value::Object(map) => {
            for (key, mut item) in std::mem::take(map) {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                render_strings(&mut item, &child, render)?;
                // A map key (a `url.cookies` name) is cask text too; a
                // struct's field name renders to itself.
                map.insert(render(&format!("{child} key"), &key)?, item);
            }
        }
        _ => {}
    }
    Ok(())
}

/// The four hooks of a rendered cask config in stanza order: `preflight`,
/// `postflight`, `uninstall_preflight`, `uninstall_postflight`.
///
/// Per hook, a non-blank `*_steps` body is written under the `_steps`
/// stanza, else the deprecated raw Ruby body under the old stanza.
pub(super) fn cask_hooks(hooks: Option<&HomebrewCaskHooks>) -> [Option<CaskFlight<'_>>; 4] {
    let pre = hooks.and_then(|h| h.pre.as_ref());
    let post = hooks.and_then(|h| h.post.as_ref());
    fn pick<'a>(steps: Option<&'a String>, legacy: Option<&'a String>) -> Option<CaskFlight<'a>> {
        match non_blank(steps.map(String::as_str)) {
            Some(body) => Some(CaskFlight { body, steps: true }),
            None => legacy.map(|body| CaskFlight { body, steps: false }),
        }
    }
    [
        pick(
            pre.and_then(|h| h.install_steps.as_ref()),
            pre.and_then(|h| h.install.as_ref()),
        ),
        pick(
            post.and_then(|h| h.install_steps.as_ref()),
            post.and_then(|h| h.install.as_ref()),
        ),
        pick(
            pre.and_then(|h| h.uninstall_steps.as_ref()),
            pre.and_then(|h| h.uninstall.as_ref()),
        ),
        pick(
            post.and_then(|h| h.uninstall_steps.as_ref()),
            post.and_then(|h| h.uninstall.as_ref()),
        ),
    ]
}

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
/// each [`CASK_STEP_TOKENS`] variable where it was rendered, as Homebrew
/// reads it at that place (see [`with_written_tokens`]).
///
/// The guard sees a token variable's stand-in, which carries no delimiter,
/// so `{{ .AppDir }}` may be used in any templated field. A `{{…}}` written
/// literally (`{{ "{{version}}" }}` or a `{% raw %}` span) passes only when
/// it is one of Homebrew's own placeholders ([`HOMEBREW_STEP_TOKENS`])
/// inside the body of an install steps stanza, the one place Homebrew
/// expands it: a steps hook, or a steps stanza the `custom_block` opens.
/// Anywhere else, and for any other name, it fails the guard. A stand-in
/// character left once the tokens are written is an error.
pub(super) fn finish_cask_text(
    ctx: &Context,
    log: &StageLogger,
    cask: GeneratedCask,
) -> Result<String> {
    crate::util::guard_no_unrendered(
        ctx,
        log,
        "homebrew cask",
        &without_step_tokens(&cask.text, &cask.step_bodies),
    )?;
    let text = with_written_tokens(&cask)?;
    refuse_stand_in_marks("the generated cask", &text)?;
    Ok(text)
}

/// The Ruby method a token variable stands for: `staged_path` for
/// `StagedPath`, `appdir` for `AppDir`.
fn method_of(token: &str) -> &str {
    &token[2..token.len() - 2]
}

/// True when `range` lies inside one of `spans`.
fn within(spans: &[Range<usize>], range: &Range<usize>) -> bool {
    spans
        .iter()
        .any(|span| span.start <= range.start && range.end <= span.end)
}

/// Whether the end of `prefix`, the start of a line of the generated cask,
/// is inside a double-quoted Ruby string: each `"` that no `\` escapes
/// opens or closes one.
fn in_double_quoted(prefix: &str) -> bool {
    let mut inside = false;
    let mut escaped = false;
    for c in prefix.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if inside => escaped = true,
            '"' => inside = !inside,
            _ => {}
        }
    }
    inside
}

/// The text of the generated cask with each token variable's stand-in
/// written as Homebrew reads it at that place:
///
/// - inside a steps body ([`GeneratedCask::step_bodies`]), the install
///   steps placeholder (`{{appdir}}`);
/// - inside the caveats heredoc, the Ruby interpolation of the cask method
///   (`#{appdir}`);
/// - inside a double-quoted string anodizer wrote, the same interpolation,
///   and the bare method as a string (`appdir.to_s`) when the variable is
///   the string's whole value, which is what RuboCop's
///   `Style/RedundantInterpolation` asks for.
///
/// A stand-in in Ruby the user wrote ([`GeneratedCask::raw_ruby`]: the
/// `custom_block` outside its steps stanzas, a deprecated hook body) is an
/// error naming the field, since anodizer cannot tell whether Ruby reads
/// that spot as code, a comment or a single-quoted string. So is one
/// outside every string of the text anodizer wrote.
fn with_written_tokens(cask: &GeneratedCask) -> Result<String> {
    let text = &cask.text;
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    while let Some(open) = text[copied..].find(STAND_IN_MARKS[0]) {
        let start = copied + open;
        let found = CASK_STEP_TOKENS
            .iter()
            .find(|(name, _)| text[start..].starts_with(&stand_in(name)));
        let Some((name, token)) = found else {
            out.push_str(&text[copied..start + STAND_IN_MARKS[0].len_utf8()]);
            copied = start + STAND_IN_MARKS[0].len_utf8();
            continue;
        };
        let at = start..start + stand_in(name).len();
        let method = method_of(token);
        out.push_str(&text[copied..start]);
        copied = at.end;
        if within(&cask.step_bodies, &at) {
            out.push_str(token);
            continue;
        }
        if let Some((_, field)) = cask
            .raw_ruby
            .iter()
            .find(|(span, _)| within(std::slice::from_ref(span), &at))
        {
            bail!(
                "homebrew cask: {field} uses {name} outside an install steps stanza, where \
                 anodizer cannot tell how Ruby reads it; write Homebrew's own \
                 #{{{method}}} inside a double-quoted Ruby string there, or move the line \
                 into a *_steps stanza (the hook's install_steps or uninstall_steps, or a \
                 steps stanza in custom_block), where {name} is written as Homebrew's \
                 install steps token"
            );
        }
        if within(&cask.heredoc_bodies, &at) {
            out.push_str(&format!("#{{{method}}}"));
            continue;
        }
        let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
        let prefix = &text[line_start..start];
        if !in_double_quoted(prefix) {
            let line = text[line_start..].lines().next().unwrap_or_default().trim();
            bail!(
                "homebrew cask: a cask field writes {name} as Ruby code, outside a Ruby \
                 string, in the cask line {line:?}; StagedPath and AppDir can stand only \
                 inside a quoted value of a cask field"
            );
        }
        let whole = prefix.ends_with('"')
            && !in_double_quoted(&prefix[..prefix.len() - 1])
            && text[at.end..].starts_with('"');
        if whole {
            out.pop();
            out.push_str(&format!("{method}.to_s"));
            copied += 1;
        } else {
            out.push_str(&format!("#{{{method}}}"));
        }
    }
    out.push_str(&text[copied..]);
    Ok(out)
}

/// `literal`, a double-quoted Ruby string anodizer writes, as
/// [`with_written_tokens`] will write it, so a list sorted or a hash
/// aligned by its literals is sorted and aligned by the text the cask
/// ends up holding.
pub(super) fn written_literal(literal: &str) -> String {
    for (name, token) in CASK_STEP_TOKENS {
        if literal == format!("\"{}\"", stand_in(name)) {
            return format!("{}.to_s", method_of(token));
        }
    }
    CASK_STEP_TOKENS
        .iter()
        .fold(literal.to_string(), |text, (name, token)| {
            text.replace(&stand_in(name), &format!("#{{{}}}", method_of(token)))
        })
}

/// `text` with every Homebrew placeholder that lies inside one of the
/// `step_bodies` ranges removed. The ranges come from the cask writer, so a
/// heredoc or a nested `end` in a body cannot move a stanza's bounds.
fn without_step_tokens(text: &str, step_bodies: &[Range<usize>]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while let Some(open) = text[at..].find("{{") {
        let start = at + open;
        at = start + 2;
        let Some(len) = anodizer_core::template::block_len(&text[start..]) else {
            break;
        };
        let end = start + len;
        let name = &text[start + 2..end - 2];
        let in_steps = step_bodies
            .iter()
            .any(|body| body.start <= start && end <= body.end);
        if in_steps && HOMEBREW_STEP_TOKENS.contains(&name) {
            out.push_str(&text[copied..start]);
            copied = end;
            at = end;
        }
    }
    out.push_str(&text[copied..]);
    out
}
