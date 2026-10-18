//! Pre-publish preflight configuration.
//!
//! The `preflight:` block tunes the live publisher-state / credential probes
//! that run before any publisher mutates an external registry. The probes
//! themselves are always read-only; this block only changes how their
//! outcomes gate the release.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Top-level `preflight:` block.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct PreflightConfig {
    /// Promote INDETERMINATE preflight outcomes to hard blockers. An
    /// indeterminate outcome is one where a probe could not reach a verdict —
    /// a 5xx, a 429 / rate-limit, a transport failure, or a response that
    /// hides the permission the publish path needs. By default those degrade
    /// to warnings so a transient upstream blip cannot abort a release whose
    /// credentials are actually valid; `strict: true` makes them abort the
    /// release (fail-closed). Definitive failures (credentials rejected,
    /// target missing) keep their required→blocker / optional→warning
    /// severity regardless of this setting.
    ///
    /// The global `--strict` flag does the same, and three more things this
    /// field does not do: a missing rollback scope becomes a blocker, a
    /// configured feature that would skip itself with a warning fails the
    /// run, and a template that fails to render fails the run (without
    /// `--strict` a publisher template render error logs a warning and keeps
    /// the raw text).
    pub strict: bool,
    /// The longest the `cargo publish --dry-run` simulation may take, as a
    /// duration (`"30m"`, `"1h"`). The dry run packages and builds every
    /// crate the release publishes, so its time grows with the project: a
    /// cold build of a large workspace can take longer than the default.
    /// A run past the limit is ended with every process it started, and the
    /// preflight warns that it did not finish and relies on the
    /// partial-publish index check alone. Default: `15m`, below the 25-minute
    /// `timeout-minutes` of anodizer's own preflight job. Zero is refused when
    /// the config loads.
    #[serde(deserialize_with = "crate::config::deserialize_time_limit")]
    pub cargo_dry_run_timeout: Option<crate::config::HumanDuration>,
}

impl PreflightConfig {
    /// The limit of the `cargo publish --dry-run` simulation when
    /// `cargo_dry_run_timeout` is unset.
    pub const DEFAULT_CARGO_DRY_RUN_TIMEOUT: std::time::Duration =
        std::time::Duration::from_secs(15 * 60);

    /// The limit the simulation runs under: the configured one, else the
    /// default.
    pub fn cargo_dry_run_timeout(&self) -> std::time::Duration {
        self.cargo_dry_run_limit().limit()
    }

    /// The [`ToolLimit`](crate::run::ToolLimit) the simulation's `cargo`
    /// runs under, named by the key that raises it.
    pub fn cargo_dry_run_limit(&self) -> crate::run::ToolLimit {
        crate::run::ToolLimit::new(
            "cargo",
            "preflight.cargo_dry_run_timeout",
            self.cargo_dry_run_timeout.as_ref(),
            Self::DEFAULT_CARGO_DRY_RUN_TIMEOUT,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_yaml_yields_defaults() {
        let c: PreflightConfig = serde_yaml_ng::from_str("{}").unwrap();
        assert_eq!(c, PreflightConfig::default());
        assert!(!c.strict, "strict is opt-in");
    }

    #[test]
    fn strict_true_parses() {
        let c: PreflightConfig = serde_yaml_ng::from_str("strict: true").unwrap();
        assert!(c.strict);
    }

    #[test]
    fn the_default_dry_run_limit_ends_before_the_preflight_job_is_cancelled() {
        let workflow = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.github/workflows/release.yml");
        let text = std::fs::read_to_string(&workflow).expect("read release.yml");
        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&text).expect("parse release.yml");
        let minutes = doc["jobs"]["preflight"]["timeout-minutes"]
            .as_u64()
            .expect("the preflight job sets timeout-minutes");
        let job = std::time::Duration::from_secs(minutes * 60);
        assert!(
            PreflightConfig::DEFAULT_CARGO_DRY_RUN_TIMEOUT < job,
            "the dry run's default limit {:?} must end before the preflight job's {minutes}m",
            PreflightConfig::DEFAULT_CARGO_DRY_RUN_TIMEOUT
        );
        assert_eq!(
            PreflightConfig::default().cargo_dry_run_timeout(),
            PreflightConfig::DEFAULT_CARGO_DRY_RUN_TIMEOUT
        );
        let c: PreflightConfig = serde_yaml_ng::from_str("cargo_dry_run_timeout: 40m").unwrap();
        assert_eq!(
            c.cargo_dry_run_timeout(),
            std::time::Duration::from_secs(40 * 60)
        );
        let zero = serde_yaml_ng::from_str::<PreflightConfig>("cargo_dry_run_timeout: 0s");
        assert!(zero.is_err(), "zero is refused");
    }

    #[test]
    fn unknown_field_rejected() {
        let res: Result<PreflightConfig, _> = serde_yaml_ng::from_str("strict: true\nbogus: 1\n");
        assert!(res.is_err(), "deny_unknown_fields must reject typos");
    }
}
