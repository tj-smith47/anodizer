use super::*;

impl Context {
    pub fn is_dry_run(&self) -> bool {
        self.options.dry_run
    }

    pub fn is_snapshot(&self) -> bool {
        self.options.snapshot
    }

    /// Whether this run builds only a subset of the configured targets — either
    /// a `--split` / `--targets` determinism shard (`partial_target`) or a
    /// host-only `--single-target` build.
    ///
    /// A publisher whose eligible artifact is legitimately absent on a
    /// restricted build (e.g. a Windows-only publisher on a Linux single-target
    /// snapshot) must self-skip its schema validation rather than error: the
    /// artifact reaches another target, not a misconfiguration. On a FULL build
    /// the same absence IS a misconfiguration and must be reported. `--single-target`
    /// (`single_target`) is clap-exclusive with `--targets` / `--host-targets`
    /// (which populate `partial_target`), but NOT with `--split` (a split shard
    /// resolves its own `partial_target` from `partial.by` yet may still be
    /// scoped to the host target), so both signals can be set at once; this OR
    /// is the single "restricted build" predicate the per-publisher validators
    /// gate their no-artifact skip on, correct whether one or both are set.
    pub fn is_target_restricted_build(&self) -> bool {
        self.options.partial_target.is_some() || self.options.single_target.is_some()
    }

    /// The configured targets this run builds
    /// ([`crate::partial::run_kept_targets`] over its `--single-target` and
    /// its `--targets` / `--split` filter).
    pub fn run_kept_targets(&self, configured: &[String]) -> Vec<String> {
        crate::partial::run_kept_targets(
            self.options.single_target.as_deref(),
            self.options.partial_target.as_ref(),
            configured,
        )
    }

    /// Whether this run is `anodizer release --publish-only` (publishing a
    /// preserved dist rather than building from source).
    ///
    /// The preserved dist holds the release assets, not the raw cargo output
    /// they were built from, so a stage that reads a build-time path must
    /// tolerate its absence here rather than assume the file is on disk.
    pub fn is_publish_only(&self) -> bool {
        self.options.publish_only
    }

    pub fn is_strict(&self) -> bool {
        self.options.strict
    }

    /// Effective preflight strictness: the global `--strict` or the
    /// config-level `preflight.strict` — either one turns it on. Under
    /// strict preflight, indeterminate probe outcomes (Unknown publisher
    /// state, 5xx / rate-limit / network failure / undeterminable
    /// permissions) become hard blockers instead of warnings. Definitive
    /// failures keep their required→blocker / optional→warning severity
    /// either way.
    pub fn preflight_is_strict(&self) -> bool {
        self.options.strict || self.config.preflight.strict
    }

    /// Toggle the runtime strict-render flag (see the `render_strict` field).
    ///
    /// The pre-publish guard calls this with `true` before its render pass and
    /// restores the prior value after, so render-error swallowing is suppressed
    /// only for that in-memory validation — production publish renders stay
    /// lenient unless the user passed the global `--strict`. Returns the prior
    /// value so the caller can restore it.
    pub fn set_render_strict(&self, on: bool) -> bool {
        self.render_strict.replace(on)
    }

    /// Whether template renders should propagate errors (strict) rather than
    /// warn-and-fall-back-to-raw (lenient).
    ///
    /// True when EITHER the guard's transient `render_strict` flag is set OR the
    /// user passed the global `--strict`, so a malformed publisher/announce
    /// template fails loud under the guard and under `--strict` everywhere.
    pub fn render_is_strict(&self) -> bool {
        self.render_strict.get() || self.is_strict()
    }

    /// In strict mode, return an error. In normal mode, log a warning and continue.
    /// Use this for any situation where a configured feature silently skips.
    pub fn strict_guard(&self, log: &crate::log::StageLogger, msg: &str) -> anyhow::Result<()> {
        if self.options.strict {
            anyhow::bail!("{} (strict mode)", msg);
        }
        log.warn(msg);
        Ok(())
    }

    /// Returns `true` (after a verbose skip line) when this run does not act
    /// on the release owner crate, so a stage producing a repository-level
    /// artifact (source archive, source RPM, install script, templated file,
    /// whole-project SBOM) builds and registers nothing. See
    /// [`crate::config::Config::runs_repository_level_artifacts`].
    ///
    /// When the run acts on the owner but skips its release (its workspace's
    /// `skip:` or its `release.skip`), the artifact is still built for the
    /// publishers that take it, and a warning says no release uploads it.
    pub fn skip_repository_level(&self, log: &crate::log::StageLogger, what: &str) -> bool {
        if self
            .config
            .runs_repository_level_artifacts(&self.options.selected_crates)
        {
            let owner = self.config.release_owner_crate_name();
            if !self.config.crate_universe().is_empty()
                && crate::crate_scope::release_skip_configured(self, owner)
            {
                log.warn(&format!(
                    "no release in this run uploads the {what} of crate '{owner}', whose \
                     release is skipped"
                ));
            }
            return false;
        }
        log.verbose(&format!(
            "skipped {what} — owned by crate '{}', which this run does not release",
            self.config.release_owner_crate_name()
        ));
        true
    }

    /// Defense-in-depth helper for upload-style stages.
    ///
    /// Returns `true` (after logging the skip) when the context is in snapshot
    /// mode. Stages that perform external uploads (registries, package indexes,
    /// object storage, snap store, …) call this at entry so they no-op even
    /// when invoked directly without the orchestration layer's auto-skip.
    /// Centralising the check keeps every publish stage consistent and avoids
    /// per-stage copy-paste.
    pub fn skip_in_snapshot(&self, log: &crate::log::StageLogger, stage: &str) -> bool {
        if self.is_snapshot() {
            // The stage name stays in the line: this guard fires on direct
            // stage invocation, where no pipeline section header has named
            // the stage yet.
            log.status(&format!("skipped {stage} — snapshot mode"));
            true
        } else {
            false
        }
    }

    pub fn is_nightly(&self) -> bool {
        self.options.nightly
    }

    /// Set the `ReleaseURL` template variable.
    ///
    /// Should be called after a GitHub release is created, with the URL of
    /// the created release (e.g. `https://github.com/owner/repo/releases/tag/v1.0.0`).
    pub fn set_release_url(&mut self, url: &str) {
        self.template_vars.set("ReleaseURL", url);
    }

    /// Record `url` as `crate_name`'s release URL
    /// ([`StageOutputs::crate_release_urls`](crate::context::StageOutputs::crate_release_urls))
    /// and set `ReleaseURL` to it, so the crate's template scope renders it
    /// after the release stage moves on to the next crate.
    pub fn record_release_url(&mut self, crate_name: &str, url: &str) {
        self.stage_outputs
            .crate_release_urls
            .insert(crate_name.to_string(), url.to_string());
        self.set_release_url(url);
    }
}
