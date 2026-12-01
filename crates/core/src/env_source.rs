//! Process-env-or-injected-map abstraction for reads in production code.
//!
//! Production code reads environment variables through
//! [`Context::env_var`](crate::context::Context::env_var), which routes
//! through an injected [`EnvSource`] trait object. Production code uses
//! [`ProcessEnvSource`] (calls `std::env::var`); tests inject a
//! [`MapEnvSource`] via
//! `TestContextBuilder::env`
//! to drive deterministic branches without mutating the process env.
//!
//! ```no_run
//! use anodizer_core::{EnvSource, MapEnvSource, ProcessEnvSource};
//!
//! let prod = ProcessEnvSource;
//! let _ = prod.var("PATH");
//!
//! let test_src = MapEnvSource::new()
//!     .with("GITHUB_TOKEN", "ghp_synthetic")
//!     .with("CI", "true");
//! assert_eq!(test_src.var("GITHUB_TOKEN"), Some("ghp_synthetic".to_string()));
//! assert_eq!(test_src.var("MISSING"), None);
//! ```

use std::collections::HashMap;
use std::sync::Arc;

/// Whether a `CI` value marks a CI run: any value that is not blank,
/// `false` or `0` (case and surrounding space ignored), as GitHub Actions,
/// GitLab and most hosted runners set it (`true`) and as CI services that
/// set it to a number or a name do. `CI=false` and `CI=0` are how an
/// operator says the run is not a CI one.
///
/// ```
/// use anodizer_core::env_source::is_ci_value;
/// assert!(is_ci_value(Some("true")));
/// assert!(is_ci_value(Some("1")));
/// assert!(is_ci_value(Some("yes")));
/// assert!(!is_ci_value(Some("false")));
/// assert!(!is_ci_value(Some(" FALSE ")));
/// assert!(!is_ci_value(Some("0")));
/// assert!(!is_ci_value(Some(" ")));
/// assert!(!is_ci_value(None));
/// ```
#[must_use]
pub fn is_ci_value(ci: Option<&str>) -> bool {
    ci.map(str::trim)
        .is_some_and(|v| !v.is_empty() && !crate::config::is_false_spelling(v))
}

/// Whether this process runs under CI: [`is_ci_value`] of its `CI` variable.
#[must_use]
pub fn runs_under_ci() -> bool {
    var_is_ci("CI")
}

/// [`is_ci_value`] of this process's variable `name` (`GITLAB_CI`,
/// `BUILDKITE`), a value that is not UTF-8 read lossily.
#[must_use]
pub fn var_is_ci(name: &str) -> bool {
    let value = std::env::var_os(name);
    is_ci_value(value.as_deref().map(|v| v.to_string_lossy()).as_deref())
}

/// Read-only lookup for an environment variable name.
///
/// Production code wires up [`ProcessEnvSource`] (which calls
/// `std::env::var`). Tests wire up [`MapEnvSource`] to drive
/// deterministic branches without mutating the process env.
pub trait EnvSource: Send + Sync {
    /// Look up `name` and return its value, or `None` if unset.
    fn var(&self, name: &str) -> Option<String>;

    /// Snapshot every `(name, value)` pair this source can enumerate.
    ///
    /// Callers that need to scan the whole env (e.g. the determinism
    /// harness's Windows inherit-everything pass, which drops a
    /// credential deny-list out of the host env) use this instead of
    /// `std::env::vars()` so a test can inject a closed map of fixture
    /// entries.
    ///
    /// Required (no default): log/announce secret redaction builds its
    /// mask table from this snapshot, so a source that returned an empty
    /// `Vec` here would silently disable redaction while `var(...)` lookups
    /// kept working — a silent-failure footgun. Forcing every impl to
    /// provide `vars()` turns that mistake into a compile error. A source
    /// that genuinely cannot enumerate must return its full point-lookup
    /// domain (or, if truly unbounded, be reworked — never fall back to an
    /// empty snapshot).
    fn vars(&self) -> Vec<(String, String)>;
}

/// The proxy variables a child reads, both cases (curl and git read the
/// lower-case ones, reqwest either).
pub const PROXY_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

/// The variables that decide where a child's network requests go: the proxy
/// variables in both cases (curl and git read the lower-case ones, reqwest
/// either), the hosts that skip the proxy, and the transports git may use.
/// A child spawned with a cleared environment is given these from the
/// parent, so a run behind a proxy keeps it and a test's guarded run stays
/// guarded.
pub const NETWORK_ROUTE_VARS: &[&str] = &[
    PROXY_VARS[0],
    PROXY_VARS[1],
    PROXY_VARS[2],
    PROXY_VARS[3],
    PROXY_VARS[4],
    PROXY_VARS[5],
    "NO_PROXY",
    "no_proxy",
    "GIT_ALLOW_PROTOCOL",
];

/// The base hooks a test points at a loopback server (`ANODIZER_GITHUB_API_BASE`
/// is read only by a build with the `test-helpers` feature; the registry
/// bases only under `ANODIZE_TEST_HARNESS=1`), and the folder of the Windows
/// console code-page records (read only by a `test-helpers` build). An
/// anodizer child the determinism harness spawns is given these from the
/// parent, so a guarded test's inner run reaches the same servers and the
/// same records.
pub const TEST_HOOK_VARS: &[&str] = &[
    "ANODIZER_GITHUB_API_BASE",
    "ANODIZE_TEST_HARNESS",
    "ANODIZER_TEST_CRATES_IO_INDEX_BASE",
    "ANODIZER_TEST_CRATES_IO_API_BASE",
    "ANODIZER_TEST_CRATES_IO_STATIC_BASE",
    "ANODIZER_TEST_AUR_RPC_BASE",
    "ANODIZER_TEST_SNAP_INFO_BASE",
    crate::tool_detect::CONSOLE_PAGES_DIR_HOOK,
];

/// Give `cmd`, spawned with a cleared environment, the [`NETWORK_ROUTE_VARS`]
/// `env` holds.
pub fn pass_network_route<E: EnvSource + ?Sized>(cmd: &mut std::process::Command, env: &E) {
    for key in NETWORK_ROUTE_VARS {
        if let Some(value) = env.var(key) {
            cmd.env(key, value);
        }
    }
}

/// Production implementation that reads `std::env::var`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessEnvSource;

impl EnvSource for ProcessEnvSource {
    fn var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn vars(&self) -> Vec<(String, String)> {
        std::env::vars().collect()
    }
}

/// Map-backed implementation for tests. Built from any
/// `IntoIterator<Item=(K,V)>` (including `HashMap<K, V>` via the
/// [`From`] impl below) or fluently via [`MapEnvSource::with`].
#[derive(Debug, Clone, Default)]
pub struct MapEnvSource {
    inner: HashMap<String, String>,
}

impl MapEnvSource {
    /// Create an empty source. Use [`MapEnvSource::with`] to seed entries
    /// fluently, or [`MapEnvSource::set`] for the mutable form.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert `(k, v)` and return `self` so calls can chain.
    pub fn with<K: Into<String>, V: Into<String>>(mut self, k: K, v: V) -> Self {
        self.inner.insert(k.into(), v.into());
        self
    }

    /// Insert `(k, v)` in place. Returns `&mut self` for chained mutation.
    pub fn set<K: Into<String>, V: Into<String>>(&mut self, k: K, v: V) -> &mut Self {
        self.inner.insert(k.into(), v.into());
        self
    }
}

impl<K, V> From<HashMap<K, V>> for MapEnvSource
where
    K: Into<String>,
    V: Into<String>,
{
    fn from(map: HashMap<K, V>) -> Self {
        Self {
            inner: map.into_iter().map(|(k, v)| (k.into(), v.into())).collect(),
        }
    }
}

impl EnvSource for MapEnvSource {
    fn var(&self, name: &str) -> Option<String> {
        self.inner.get(name).cloned()
    }

    fn vars(&self) -> Vec<(String, String)> {
        self.inner
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

/// An [`EnvSource`] that overlays a small map of override entries on top of a
/// base source.
///
/// A lookup returns the override value when the name is present **and
/// non-empty**; otherwise it delegates to the base source. This lets a caller
/// inject one or two synthetic variables (e.g. a short-lived credential issued
/// at runtime) so that env-driven code paths — scope-availability probes,
/// token resolvers — observe the injected value without mutating the process
/// environment or discarding the base source's other variables.
///
/// An empty override string is treated as "not set" and falls through to the
/// base, matching how the rest of the codebase treats an empty credential
/// (`is_some_and(|t| !t.is_empty())`): overlaying `("X", "")` cannot mask a
/// real base value.
///
/// ```
/// use std::sync::Arc;
/// use anodizer_core::{EnvSource, LayeredEnvSource, MapEnvSource};
///
/// let base: Arc<dyn EnvSource> = Arc::new(MapEnvSource::new().with("A", "base-a"));
/// let layered = LayeredEnvSource::new(base, [("A", "override-a"), ("B", "override-b")]);
/// assert_eq!(layered.var("A"), Some("override-a".to_string())); // override wins
/// assert_eq!(layered.var("B"), Some("override-b".to_string())); // override-only key
/// assert_eq!(layered.var("MISSING"), None);                     // neither has it
/// ```
#[derive(Clone)]
pub struct LayeredEnvSource {
    base: Arc<dyn EnvSource>,
    overrides: HashMap<String, String>,
}

impl LayeredEnvSource {
    /// Wrap `base` with the given `(name, value)` overrides. Empty override
    /// values are retained but treated as absent by [`LayeredEnvSource::var`]
    /// (they fall through to the base).
    pub fn new<I, K, V>(base: Arc<dyn EnvSource>, overrides: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self {
            base,
            overrides: overrides
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        }
    }
}

impl EnvSource for LayeredEnvSource {
    fn var(&self, name: &str) -> Option<String> {
        match self.overrides.get(name) {
            Some(v) if !v.is_empty() => Some(v.clone()),
            _ => self.base.var(name),
        }
    }

    fn vars(&self) -> Vec<(String, String)> {
        // Start from the base snapshot, then apply non-empty overrides so a
        // whole-env scan (e.g. the determinism inherit-everything pass) sees
        // the overlaid value in place of the base one.
        let mut merged: HashMap<String, String> = self.base.vars().into_iter().collect();
        for (k, v) in &self.overrides {
            if !v.is_empty() {
                merged.insert(k.clone(), v.clone());
            }
        }
        merged.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every production body that names the `CI` variable decides through
    /// [`is_ci_value`] (or [`runs_under_ci`] / [`var_is_ci`]), so one value
    /// never marks a CI run for one reader and not for another.
    #[test]
    fn every_production_ci_read_decides_through_the_one_predicate() {
        use crate::test_helpers::test_sources::{production_corpus, without_comments};
        const PREDICATES: &[&str] = &["is_ci_value(", "runs_under_ci(", "var_is_ci("];
        const CI_WRITES: &[&str] = &["insert(\"CI\".into(), ", ".env(\"CI\", "];
        let mut readers = 0;
        let mut offenders = Vec::new();
        for source in production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            if path.ends_with("core/src/env_source.rs") {
                continue;
            }
            for body in &source.bodies {
                let body = without_comments(body);
                let decides = PREDICATES.iter().any(|p| body.contains(p));
                readers += usize::from(decides);
                // Setting the variable on a child decides nothing.
                let read = CI_WRITES.iter().fold(body.clone(), |b, w| b.replace(w, ""));
                if read.contains("\"CI\"") && !decides {
                    let name = body.lines().next().unwrap_or_default().trim().to_string();
                    offenders.push(format!("{path}: {name}"));
                }
            }
        }
        // tool_limit and the color default.
        assert!(
            readers >= 2,
            "the scan found only {readers} bodies deciding CI"
        );
        assert!(
            offenders.is_empty(),
            "a body names the CI variable without deciding through env_source::is_ci_value:\n{}",
            offenders.join("\n")
        );
    }

    #[test]
    fn a_ci_value_that_is_not_blank_false_or_zero_marks_a_ci_run() {
        for v in ["true", "TRUE", "1", "yes", " true ", "woodpecker"] {
            assert!(is_ci_value(Some(v)), "CI={v:?}");
        }
        for v in [
            None,
            Some(""),
            Some(" "),
            Some("\t\n"),
            Some("false"),
            Some("False"),
            Some(" FALSE "),
            Some("0"),
        ] {
            assert!(!is_ci_value(v), "CI={v:?}");
        }
    }
    use crate::test_helpers::env::{EnvGuard, env_mutex};

    /// Picked deliberately weird so a real CI / dev shell will not have it
    /// set. Used by the "unset variable" tests below.
    const UNSET_VAR: &str = "ANODIZER_T3_FIXTURE_UNSET_VAR";

    #[test]
    fn process_env_source_reads_actual_env() {
        let _g = env_mutex().lock().unwrap_or_else(|e| e.into_inner());
        let key = "ANODIZER_T3_PROCESS_ENV_FIXTURE";
        // This is the contract test for ProcessEnvSource — it must observe the
        // *real* process env, so there is no injection point to route through.
        let _env = EnvGuard::set(key, "from-process-env");
        assert_eq!(
            ProcessEnvSource.var(key),
            Some("from-process-env".to_string())
        );
    }

    #[test]
    fn process_env_source_returns_none_for_unset_var() {
        assert_eq!(ProcessEnvSource.var(UNSET_VAR), None);
    }

    #[test]
    fn map_env_source_returns_inserted_value() {
        let src = MapEnvSource::new().with("K", "V");
        assert_eq!(src.var("K"), Some("V".to_string()));
    }

    #[test]
    fn map_env_source_returns_none_for_missing_key() {
        let src = MapEnvSource::new().with("K", "V");
        assert_eq!(src.var("OTHER"), None);
    }

    #[test]
    fn layered_env_source_override_wins_over_base() {
        let base: Arc<dyn EnvSource> = Arc::new(MapEnvSource::new().with("K", "base"));
        let layered = LayeredEnvSource::new(base, [("K", "overridden")]);
        assert_eq!(layered.var("K"), Some("overridden".to_string()));
    }

    #[test]
    fn layered_env_source_empty_override_falls_through_to_base() {
        let base: Arc<dyn EnvSource> = Arc::new(MapEnvSource::new().with("K", "base"));
        let layered = LayeredEnvSource::new(base, [("K", "")]);
        // An empty override must not mask the real base value.
        assert_eq!(layered.var("K"), Some("base".to_string()));
    }

    #[test]
    fn layered_env_source_unset_falls_through_to_base() {
        let base: Arc<dyn EnvSource> = Arc::new(MapEnvSource::new().with("BASE_ONLY", "b"));
        let layered = LayeredEnvSource::new(base, [("OTHER", "o")]);
        // A name only the base knows resolves through the base.
        assert_eq!(layered.var("BASE_ONLY"), Some("b".to_string()));
        // A name neither knows is None.
        assert_eq!(layered.var("NEITHER"), None);
        // The override-only name still resolves.
        assert_eq!(layered.var("OTHER"), Some("o".to_string()));
    }

    #[test]
    fn layered_env_source_vars_merges_base_and_overrides() {
        let base: Arc<dyn EnvSource> =
            Arc::new(MapEnvSource::new().with("A", "base-a").with("B", "b"));
        let layered = LayeredEnvSource::new(base, [("A", "over-a"), ("C", "c")]);
        let map: HashMap<String, String> = layered.vars().into_iter().collect();
        assert_eq!(map.get("A").map(String::as_str), Some("over-a"));
        assert_eq!(map.get("B").map(String::as_str), Some("b"));
        assert_eq!(map.get("C").map(String::as_str), Some("c"));
    }

    #[test]
    fn map_env_source_from_hashmap_preserves_entries() {
        let mut m: HashMap<&str, &str> = HashMap::new();
        m.insert("A", "1");
        m.insert("B", "2");
        let src: MapEnvSource = m.into();
        assert_eq!(src.var("A"), Some("1".to_string()));
        assert_eq!(src.var("B"), Some("2".to_string()));
        assert_eq!(src.var("C"), None);
    }
}
