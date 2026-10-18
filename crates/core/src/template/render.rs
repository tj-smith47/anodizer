use anyhow::{Context as _, Result};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use tera::TeraResult;

use crate::env_source::{EnvSource, ProcessEnvSource};
use crate::template_preprocess::{
    check_block_expressions, check_target_variant_calls, preprocess, protect_shell_param_length,
    restore_shell_param_length,
};

use super::base_tera::{BASE_TERA, translate_go_time_format};
use super::engine_adapter::{JsonRegisterExt, double_string_literal_backslashes};
use super::vars::{ENV_REF_RE, NUMERIC_FIELDS, TemplateVars};

/// Insert a string map into the context in sorted key order.
///
/// tera 2.0 preserves insertion order (`preserve_order` feature), which for a
/// `HashMap` would be a random per-process order. Sorting into a `BTreeMap`
/// before insert guarantees `{% for k, v in Env %}` iterates keys sorted,
/// deterministically, regardless of how `serde_json`'s own map type is
/// configured elsewhere in the workspace.
fn insert_sorted(ctx: &mut tera::Context, key: &'static str, map: &HashMap<String, String>) {
    let sorted: BTreeMap<&str, &str> = map.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    ctx.insert(key, &sorted);
}

/// Build a `tera::Context` from `TemplateVars`, pre-populating missing env var
/// keys referenced in the template with empty strings.
///
/// An empty string is returned for `{{ .Env.NONEXISTENT }}`, with no
/// error. Tera's strict mode would error on a missing map key, so the
/// preprocessed template is scanned for `Env.VARNAME` references and every
/// referenced key is ensured to exist in the env map (defaulting to "").
///
/// Fallback semantics: when an `Env.X` key is not in `TemplateVars::env`,
/// `std::env::var(X)` is consulted before defaulting to `""`. This is
/// intentional — these semantics let a user reference any
/// process env var via `{{ Env.X }}`, and the `StageLogger`-level
/// redaction layer (see `crate::redact`) prevents accidental secret
/// prints in the rendered output. A `*_TOKEN` / `*_KEY` / `*_PASSWORD`
/// value flowing through here is redacted before it reaches stderr.
fn build_tera_context_for_template(
    vars: &TemplateVars,
    preprocessed: &str,
    host_env: &dyn EnvSource,
) -> tera::Context {
    // Discover all Env.VARNAME references in the template.
    let referenced_env_keys: Vec<String> = ENV_REF_RE
        .captures_iter(preprocessed)
        .map(|cap| cap[1].to_string())
        .collect();

    // Build an env map that includes all referenced keys, defaulting missing ones to "".
    let mut env_with_defaults = HashMap::new();
    for key in &referenced_env_keys {
        if !vars.env.contains_key(key.as_str()) {
            // Check the injected host env as fallback before defaulting to "".
            let value = host_env.var(key).unwrap_or_default();
            env_with_defaults.insert(key.clone(), value);
        }
    }
    // Overlay with the actual env vars from TemplateVars.
    for (k, v) in &vars.env {
        env_with_defaults.insert(k.clone(), v.clone());
    }

    let mut augmented_vars = vars.clone();
    augmented_vars.env = env_with_defaults;

    build_tera_context(&augmented_vars)
}

/// Build a `tera::Context` from `TemplateVars`.
/// - Regular vars are inserted at the top level: `ProjectName`, `Version`, etc.
/// - Env vars are nested under an `Env` key as a HashMap, so `{{ Env.GITHUB_TOKEN }}` works.
/// - String values of `"true"` / `"false"` are inserted as bools so `{% if Var %}` works.
/// - Known numeric fields (`Major`, `Minor`, `Patch`, `Timestamp`, `CommitTimestamp`)
///   are inserted as integers so `{% if Major == 1 %}` works correctly.
fn build_tera_context(vars: &TemplateVars) -> tera::Context {
    let mut ctx = tera::Context::new();
    for (k, v) in &vars.vars {
        // For known numeric fields, parse as i64 and insert as a number so
        // Tera comparisons like `{% if Major == 1 %}` work correctly.
        if NUMERIC_FIELDS.contains(&k.as_str())
            && let Ok(n) = v.parse::<i64>()
        {
            ctx.insert(k.clone(), &n);
            continue;
        }
        match v.as_str() {
            "true" => ctx.insert(k.clone(), &true),
            "false" => ctx.insert(k.clone(), &false),
            _ => ctx.insert(k.clone(), v),
        }
    }
    insert_sorted(&mut ctx, "Env", &vars.env);

    // Always insert Var (even when empty) so that referencing the `Var`
    // namespace does not produce a hard Tera error. Accessing a missing key
    // within the map still requires `| default(value="")`. This matches
    // an empty .Var map is provided by default.
    insert_sorted(&mut ctx, "Var", &vars.custom_vars);

    // Always insert Outputs (even when empty) so that referencing the
    // `Outputs` namespace does not produce a hard Tera error. Accessing a
    // missing key within the map still requires `| default(value="")`.
    insert_sorted(&mut ctx, "Outputs", &vars.outputs);

    // Build a nested `Runtime` map for `Runtime.Goos` / `Runtime.Goarch`.
    let mut runtime = HashMap::new();
    if let Some(goos) = vars.vars.get("RuntimeGoos") {
        runtime.insert("Goos".to_string(), goos.clone());
    }
    if let Some(goarch) = vars.vars.get("RuntimeGoarch") {
        runtime.insert("Goarch".to_string(), goarch.clone());
    }
    if !runtime.is_empty() {
        insert_sorted(&mut ctx, "Runtime", &runtime);
    }

    // Insert structured values (arrays, objects) directly into the context.
    for (k, v) in &vars.structured {
        ctx.insert(k.clone(), v);
    }

    ctx
}

/// Render a template string with the given variables.
///
/// Supports both Go-style (`{{ .Field }}`) and native Tera-style (`{{ Field }}`).
/// Go-style references are preprocessed into Tera-style before rendering.
///
/// Because this uses Tera under the hood, all Tera features are available:
/// conditionals (`{% if %}` / `{% else %}` / `{% endif %}`), loops (`{% for %}`),
/// filters (`| lower`, `| upper`, `| default`, `| trim`, `| title`, `| replace`, etc.).
///
/// Custom filters are registered:
/// - `tolower` / `toupper` — aliases for Tera's built-in `lower` / `upper`
/// - `trimprefix(prefix="v")` — strip a prefix from a string
/// - `trimsuffix(suffix=".exe")` — strip a suffix from a string
pub fn render(template: &str, vars: &TemplateVars) -> Result<String> {
    render_with_env(template, vars, &ProcessEnvSource)
}

/// Render the URL template `template` against `vars`, recording whether it
/// reads a variable whose value can be a credential
/// ([`reads_a_variable_value`]), so a message prints the URL through
/// [`RenderedUrl::display`](crate::http::RenderedUrl::display) and never a
/// token templated into its query or path.
///
/// The written form a message prints for a URL that reads one has each
/// block that reads no variable rendered alone (`{{ .Version }}` becomes
/// `1.0.0`), and each block that reads one, or that does not render alone
/// (a `{% if %}`), kept as written with every crate-scoped variable in it
/// (`Tag`, `Version`, …) fixed to its value, so a rollback renders the
/// record under the tag it was sent with.
pub fn render_url(template: &str, vars: &TemplateVars) -> Result<crate::http::RenderedUrl> {
    let url = render_with_env_unmasked(template, vars, &ProcessEnvSource)
        .map_err(|e| mask_url_template_error(template, vars, &ProcessEnvSource, e, true))?;
    let carries_secret = reads_a_variable_value(template);
    let written = if carries_secret {
        let mut written = String::with_capacity(template.len());
        let mut copied = 0;
        for range in crate::template::live_block_ranges(template) {
            written.push_str(&template[copied..range.start]);
            let block = &template[range.clone()];
            match render(block, vars) {
                Ok(value) if !block_reads_a_variable(block) => written.push_str(&value),
                _ => written.push_str(&with_scoped_vars_fixed(block, vars)),
            }
            copied = range.end;
        }
        written.push_str(&template[copied..]);
        written
    } else {
        template.to_string()
    };
    Ok(crate::http::RenderedUrl::rendered(
        url,
        &written,
        carries_secret,
    ))
}

/// The URL a record kept ([`RenderedUrl::recorded`](crate::http::RenderedUrl::recorded))
/// rendered again against `vars`, for a request a later run sends to it (a
/// rollback's DELETE, a landing probe). A URL that holds no template (one
/// read no variable, or a record written before the written form was kept)
/// is sent as recorded.
///
/// # Errors
///
/// An environment variable the template reads is unset or blank in this run
/// (a missing one would render as empty and send the request to another
/// URL), or the template does not render against `vars`; the message names
/// the template as written.
pub fn render_recorded_url(
    recorded: &str,
    carries_secret: bool,
    vars: &TemplateVars,
) -> Result<crate::http::RenderedUrl> {
    if carries_secret && crate::http::is_a_template(recorded) {
        let shown = || crate::http::display_written_url(recorded);
        let unset: Vec<String> = crate::env_preflight::template_env_refs(recorded)
            .into_iter()
            .filter(|name| {
                // The same lookup the render makes: the run's variables, then
                // the process environment.
                vars.all_env()
                    .get(name)
                    .cloned()
                    .or_else(|| ProcessEnvSource.var(name))
                    .is_none_or(|v| v.trim().is_empty())
            })
            .collect();
        if !unset.is_empty() {
            anyhow::bail!(
                "render the recorded URL {}: {} not set in this run",
                shown(),
                unset.join(", ")
            );
        }
        render_url(recorded, vars).with_context(|| format!("render the recorded URL {}", shown()))
    } else {
        Ok(crate::http::RenderedUrl::new(
            recorded.to_string(),
            carries_secret,
        ))
    }
}

/// `block` with each crate-scoped variable it reads
/// ([`crate_scoped_var_names`](crate::crate_scope::crate_scoped_var_names))
/// written as a string literal of its value in `vars`, so a kept block that
/// reads both a secret and the crate's `Tag` renders the same tag when a
/// later run renders the record again in another scope. Text inside a
/// string literal and a field of another value (`.Env.Tag`) are left as
/// written.
pub(super) fn with_scoped_vars_fixed(block: &str, vars: &TemplateVars) -> String {
    let names = crate::crate_scope::crate_scoped_var_names();
    let bytes = block.as_bytes();
    let mut out = String::with_capacity(block.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        // A literal ends where the engine ends it, at the next matching
        // delimiter: a backslash escapes nothing in this template language.
        if crate::template_preprocess::string_lit::is_string_delim(b) {
            let end = crate::template_preprocess::string_lit::raw_string_end(bytes, i);
            out.push_str(&block[i..end]);
            i = end;
            continue;
        }
        let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        if (b.is_ascii_alphabetic() || b == b'_') && (i == 0 || !ident(bytes[i - 1])) {
            let end = (i..bytes.len())
                .find(|&j| !ident(bytes[j]))
                .unwrap_or(bytes.len());
            let word = &block[i..end];
            let dotted = i > 0 && bytes[i - 1] == b'.';
            let field_of_value = dotted && i > 1 && (ident(bytes[i - 2]) || bytes[i - 2] == b']');
            let next = block[end..].trim_start().as_bytes().first().copied();
            let is_call_or_arg = matches!(next, Some(b'(') | Some(b'='))
                && !block[end..].trim_start().starts_with("==");
            let literal = (!field_of_value && !is_call_or_arg && names.contains(&word))
                .then(|| vars.get(word))
                .flatten()
                .filter(|v| !v.contains('"'));
            match literal {
                Some(value) => {
                    if dotted {
                        out.pop();
                    }
                    out.push('"');
                    out.push_str(value);
                    out.push('"');
                }
                None => out.push_str(word),
            }
            i = end;
            continue;
        }
        let len = block[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&block[i..i + len]);
        i += len;
    }
    out
}

/// Whether one `{{ … }}` or `{% … %}` block names `Env`, `Var`,
/// `envOrDefault` or `get_env`.
fn block_reads_a_variable(block: &str) -> bool {
    static READS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[^A-Za-z0-9_])(?:Env|Var|envOrDefault|get_env)(?:[^A-Za-z0-9_]|$)")
            .expect("the variable-read pattern")
    });
    READS.is_match(block)
}

/// Whether `template` reads the value of an environment or a custom
/// variable: `Env` or `Var` named in a `{{ … }}` or `{% … %}` block
/// (`.Env.TOKEN`, `Env["TOKEN"]`, `{% for k, v in Env %}`, `.Var.x`, a
/// custom variable being rendered from one), or `envOrDefault` / `get_env`.
/// A filter applied to the value (`| urlencode`, `| upper`, `b64enc`) does
/// not change the answer, and neither does the variable's name: a value
/// read from the environment is what a credential is handed in, so a
/// `GIST_ID` counts as much as a `GITHUB_TOKEN`.
///
/// ```
/// use anodizer_core::template::reads_a_variable_value;
/// assert!(reads_a_variable_value("https://h/{{ .Env.GIST_ID | urlencode }}/raw"));
/// assert!(reads_a_variable_value("https://h/?t={{ envOrDefault \"T\" \"\" }}"));
/// assert!(!reads_a_variable_value("https://h/{{ .Version }}/{{ .ArtifactName }}"));
/// assert!(!reads_a_variable_value("https://h/Env/x"));
/// ```
pub fn reads_a_variable_value(template: &str) -> bool {
    crate::template::live_block_ranges(template)
        .any(|range| block_reads_a_variable(&template[range]))
}

/// The names `template` reads at the root of its context, each once in the
/// order first read: `Version` in `{{ .Version }}`, `{{ Version }}` and
/// `{{ $.Version }}`, and `Env` (never `Version`) in `{{ .Env.Version }}`.
/// A field of a value (`.Var.Tag`, `(x).Major`) is not a root name, and the
/// inside of a string literal (`{{ contains .ProjectName "Major" }}`) is
/// text, so neither is read. A bare word is read as a name, so a function
/// (`eq`, `contains`) is among them; a caller asks after the names it cares
/// about.
///
/// ```
/// use anodizer_core::template::root_variables;
/// assert_eq!(root_variables(r#"{{ eq .Env.Version "1" }}"#), ["eq", "Env"]);
/// assert_eq!(root_variables(r#"{{ contains .ProjectName "Major" }}"#), ["contains", "ProjectName"]);
/// assert_eq!(root_variables("{% if Version %}{{ $.Tag }}{% endif %}"), ["if", "Version", "Tag", "endif"]);
/// ```
pub fn root_variables(template: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for range in crate::template::live_block_ranges(template) {
        let block = crate::template::blank_string_literals(&template[range]);
        let bytes = block.as_bytes();
        let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let mut i = 0;
        while i < bytes.len() {
            if !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_')
                || (i > 0 && ident(bytes[i - 1]))
            {
                i += 1;
                continue;
            }
            let end = (i..bytes.len())
                .find(|&j| !ident(bytes[j]))
                .unwrap_or(bytes.len());
            let field_of_a_value = i >= 2
                && bytes[i - 1] == b'.'
                && (ident(bytes[i - 2]) || matches!(bytes[i - 2], b')' | b']'));
            let word = &block[i..end];
            if !field_of_a_value && !names.iter().any(|n| n == word) {
                names.push(word.to_string());
            }
            i = end;
        }
    }
    names
}

/// The variables `template` reads from its context, as the template engine
/// compiles it after the Go syntax is translated: a bare name, the root of a
/// field path (`Env` in `{{ .Env.TOKEN }}`), and every name read in a filter
/// argument, an `if` or `for` condition, or a `default` operand. A loop's own
/// variable and a function's name are not variables, so neither is listed.
///
/// ```
/// use anodizer_core::template::template_variables;
/// let read = template_variables(r#"{{ ProjectName | default(value="x") }}-{{ .Os }}"#).unwrap();
/// assert_eq!(read.into_iter().collect::<Vec<_>>(), ["Os", "ProjectName"]);
/// let read = template_variables("{{ if .Version }}v{{ end }}{% for t in Tags %}{{ t }}{% endfor %}").unwrap();
/// assert_eq!(read.into_iter().collect::<Vec<_>>(), ["Tags", "Version"]);
/// ```
pub fn template_variables(template: &str) -> Result<std::collections::BTreeSet<String>> {
    check_block_expressions(template)?;
    let preprocessed_raw = preprocess(template);
    let preprocessed = protect_shell_param_length(&preprocessed_raw)?;
    let preprocessed = double_string_literal_backslashes(preprocessed.as_ref());
    let mut tera = BASE_TERA.clone();
    tera.add_raw_template("__inline__", preprocessed.as_ref())
        .with_context(|| format!("failed to parse template: {}", template))?;
    let read = tera
        .get_template_variables("__inline__")
        .with_context(|| format!("failed to read the variables of template: {}", template))?;
    Ok(read.into_iter().map(str::to_string).collect())
}

/// Render `template` against `vars`, routing all env reads (Env.X fallback,
/// `envOrDefault` / `isEnvSet` fallback, SDE-aware `time(...)` /
/// `now_format` filters) through the injected `host_env`.
///
/// Production callers use [`render`] (which wires up [`ProcessEnvSource`]);
/// tests inject a closed `MapEnvSource` so deterministic branches can be
/// exercised without mutating the process env.
pub fn render_with_env(
    template: &str,
    vars: &TemplateVars,
    host_env: &dyn EnvSource,
) -> Result<String> {
    render_with_env_unmasked(template, vars, host_env)
        .map_err(|e| mask_url_template_error(template, vars, host_env, e, false))
}

/// `err`, a failure to render `template`, with every URL it quotes masked
/// ([`url_mask::mask_template_urls`](super::url_mask::mask_template_urls)):
/// the engine quotes the template whole, as written and as it read it after
/// the Go-syntax translation, in its message and its source excerpt, so a
/// token written literally into a userinfo, a query or a fragment would
/// otherwise print. The masked template keeps every block, so it is
/// rendered again and its error, whose excerpt points at the same block, is
/// the one returned; when masking took away what failed, the masked forms
/// are put in place of the quoted ones instead. `whole` reads the whole
/// template as one URL (a render for a URL field); otherwise a URL is a
/// `scheme://` anywhere in its text. A template holding no URL is quoted
/// as it is.
fn mask_url_template_error(
    template: &str,
    vars: &TemplateVars,
    host_env: &dyn EnvSource,
    err: anyhow::Error,
    whole: bool,
) -> anyhow::Error {
    let masked = super::url_mask::mask_template_urls(template, whole);
    if masked == template {
        return err;
    }
    if let Err(again) = render_with_env_unmasked(&masked, vars, host_env) {
        return again;
    }
    let mut text = format!("{err:#}");
    for (form, shown) in [
        (template.to_string(), masked.clone()),
        (preprocess(template), preprocess(&masked)),
    ] {
        text = text.replace(&form, &shown);
        // The excerpt quotes one line of a multi-line template.
        if form.lines().count() == shown.lines().count() {
            for (line, shown_line) in form.lines().zip(shown.lines()) {
                if line != shown_line && !line.trim().is_empty() {
                    text = text.replace(line, shown_line);
                }
            }
        }
    }
    anyhow::anyhow!(text)
}

fn render_with_env_unmasked(
    template: &str,
    vars: &TemplateVars,
    host_env: &dyn EnvSource,
) -> Result<String> {
    // Runs against the source text so the diagnostic quotes exactly what the
    // author wrote.
    check_block_expressions(template)?;
    check_target_variant_calls(template)?;
    // Shield bash `${#…}` from Tera's `{#` comment-open before parsing, so it
    // reaches the rendered output literally; the inverse restore runs on the rendered string below.
    let preprocessed_raw = preprocess(template);
    let preprocessed = protect_shell_param_length(&preprocessed_raw)?;
    // Restore 1.x raw string-literal semantics (`pattern="(\w+)"`) before
    // tera 2.0's escape-processing lexer sees the template. Runs after the
    // `${#…}` shield so comment-open collisions are already out of the text.
    let preprocessed = double_string_literal_backslashes(preprocessed.as_ref());
    let ctx = build_tera_context_for_template(vars, preprocessed.as_ref(), host_env);

    // Clone the base instance (cheap — filters carry over, no templates to clone)
    let mut tera = BASE_TERA.clone();

    // Snapshot host-env entries the closures consult into an Arc<HashMap>
    // so tera's `'static` closure requirement is met without leaking a
    // borrow of `host_env` beyond this stack frame. The snapshot is a one-
    // shot pull from the injected source: `MapEnvSource::vars()` returns
    // the fixture map; `ProcessEnvSource::vars()` returns `std::env::vars()`
    // at call time. Tera renderers run synchronously on the calling thread,
    // so the snapshot is consistent for the lifetime of the call even if
    // a sibling thread mutates process env between renders.
    let host_snapshot: HashMap<String, String> = host_env.vars().into_iter().collect();
    let host_snapshot = std::sync::Arc::new(host_snapshot);

    // Override envOrDefault and isEnvSet with closures that read from the
    // template context's Env map. This ensures .env file vars (loaded into
    // TemplateVars via set_env) are visible as well as process env vars.
    // Falls back to the injected `host_env` for vars that exist there but
    // were not explicitly added to the template context.
    let env_map = std::sync::Arc::new(vars.all_env().clone());
    let env_map_for_default = env_map.clone();
    let host_for_default = host_snapshot.clone();
    tera.register_json_function(
        "envOrDefault",
        move |args: &HashMap<String, Value>| -> TeraResult<Value> {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| tera::Error::message("envOrDefault requires `name` argument"))?;
            let default = args.get("default").and_then(|v| v.as_str()).unwrap_or("");
            // Check template context Env map first, then fall back to the
            // injected host env.
            let value = env_map_for_default
                .get(name)
                .cloned()
                .or_else(|| host_for_default.get(name).cloned())
                .unwrap_or_else(|| default.to_string());
            Ok(Value::String(value))
        },
    );

    let env_map_for_isset = env_map.clone();
    let host_for_isset = host_snapshot.clone();
    tera.register_json_function(
        "isEnvSet",
        move |args: &HashMap<String, Value>| -> TeraResult<Value> {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| tera::Error::message("isEnvSet requires `name` argument"))?;
            // Check template context Env map first, then fall back to the
            // injected host env.
            let is_set = env_map_for_isset
                .get(name)
                .map(|v| !v.is_empty())
                .unwrap_or_else(|| {
                    host_for_isset
                        .get(name)
                        .map(|v| !v.is_empty())
                        .unwrap_or(false)
                });
            Ok(Value::Bool(is_set))
        },
    );

    // BASE_TERA's `time` / `now_format` read the source date from the
    // process env; a render handed another env must read it from that one.
    // A malformed value fails only a template that asks for the time.
    let source_date =
        crate::sde::source_date_epoch_with_env(host_env).map_err(|e| format!("{e:#}"));
    let source_date_for_filter = source_date.clone();
    tera.register_json_function(
        "time",
        move |args: &HashMap<String, Value>| -> TeraResult<Value> {
            let fmt = args
                .get("format")
                .and_then(|v| v.as_str())
                .unwrap_or("%Y-%m-%dT%H:%M:%SZ");
            let chrono_fmt = translate_go_time_format(fmt);
            let now = source_date
                .clone()
                .map_err(tera::Error::message)?
                .unwrap_or_else(chrono::Utc::now);
            Ok(Value::String(now.format(&chrono_fmt).to_string()))
        },
    );

    tera.register_json_filter(
        "now_format",
        move |_value: &Value, args: &HashMap<String, Value>| {
            let fmt = args
                .get("format")
                .and_then(|v| v.as_str())
                .ok_or_else(|| tera::Error::message("now_format requires a `format` argument"))?;
            let chrono_fmt = translate_go_time_format(fmt);
            let now = source_date_for_filter
                .clone()
                .map_err(tera::Error::message)?
                .unwrap_or_else(chrono::Utc::now);
            Ok(Value::String(now.format(&chrono_fmt).to_string()))
        },
    );

    tera.add_raw_template("__inline__", preprocessed.as_ref())
        .with_context(|| format!("failed to parse template: {}", template))?;

    let rendered = tera
        .render("__inline__", &ctx)
        .with_context(|| format!("failed to render template: {}", template))?;
    Ok(restore_shell_param_length(&rendered).into_owned())
}

/// Extract the extension from an artifact filename, including compound
/// extensions like `.tar.gz`, `.tar.xz`, `.tar.zst`, `.tar.bz2`, `.tar.lz4`,
/// `.tar.sz`. Returns the extension with a leading dot (e.g. `.tar.gz`, `.exe`,
/// `.dmg`), or an empty string if there is no extension.
///
/// This is the `.ArtifactExt` behavior.
pub fn extract_artifact_ext(filename: &str) -> &str {
    // Check for compound tar extensions first
    const TAR_COMPOUND_SUFFIXES: &[&str] = &[
        ".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tar.lz4", ".tar.sz",
    ];
    let lower = filename.to_ascii_lowercase();
    for suffix in TAR_COMPOUND_SUFFIXES {
        if lower.ends_with(suffix) {
            // Return the slice from the original filename (preserving case)
            return &filename[filename.len() - suffix.len()..];
        }
    }
    // Fall back to the last dot-extension
    match filename.rfind('.') {
        Some(pos) if pos > 0 => &filename[pos..],
        _ => "",
    }
}
