use super::*;

/// The root hook lanes as `--skip` tokens, in the order a run passes
/// through them.
///
/// One token per lane, accepted identically by `anodizer release` and
/// `anodizer build`, and honored at every site that fires a lane — the root
/// block, the per-crate `crates[].before:` / `crates[].after:` blocks, and
/// the per-publisher `publish.on_error:` blocks — so one flag suppresses a
/// lane everywhere it can fire.
///
/// Tokens are kebab-case like the rest of the vocabulary, so the `on_error:`
/// block's token is `on-error`, the same shape `before_publish:` →
/// `--skip=before-publish` already uses.
///
/// `always:` is skippable deliberately. It is the run's `finally`, but
/// `--skip` is the operator's per-invocation escape hatch and the asymmetry
/// it removes is the genuinely incoherent state: `--skip=before` already
/// suppresses the setup lane, so with no `--skip=always` the teardown lane
/// would still fire against state that was never staged. The cost is stated
/// where the lane is documented — skipping `always:` means teardown does not
/// run, and whatever the run staged stays staged.
///
/// `anodizer build` has no `on_error:` lane (a failed local build is not a
/// failed release; it reaches `always:` with `ANODIZER_SUCCESS=false`), so
/// `--skip=on-error` has nothing to suppress there. It stays in build's
/// vocabulary anyway: the token set is published to machine consumers via
/// `anodizer vocabulary` and a caller's one skip list has to work on
/// whichever command a job runs.
pub const ROOT_HOOK_LANE_SKIPS: &[&str] = &["before", "after", "always", "on-error"];

/// Non-publisher `--skip` tokens for the `release` command: the pipeline
/// stage / phase names that are NOT publishers.
///
/// The publisher tokens are NOT listed here — they are derived from
/// [`PublisherKind`] and unioned in by [`VALID_RELEASE_SKIPS`], so the
/// `--skip` publisher vocabulary cannot drift from the registry. The root
/// hook lanes are not listed here either — they come from
/// [`ROOT_HOOK_LANE_SKIPS`], which `release` and `build` share. Keep ONLY
/// non-publisher, non-lane stage tokens here.
///
/// `preflight` is the gate `anodizer release` runs before any stage (the
/// same engine as the standalone `anodizer preflight`); a CI job whose
/// pre-tag step already ran it skips the second run with `--skip=preflight`.
///
/// Two pairs look like publishers but are stages and belong here:
/// `snapcraft` is the snap *build* stage (its publisher sibling is
/// `snapcraft-publish`), and `release` is the GitHub/GitLab/Gitea release
/// *stage* (its publisher sibling is `github-release`).
pub(super) const NON_PUBLISHER_RELEASE_SKIPS: &[&str] = &[
    "preflight",
    "publish",
    "sign",
    "validate",
    "sbom",
    "attest",
    "snapcraft",
    "nfpm",
    "makeself",
    "install-script",
    "appimage",
    "flatpak",
    "srpm",
    "before-publish",
    "notarize",
    "archive",
    "source",
    "build",
    "changelog",
    "release",
    "checksum",
    "upx",
    "templatefiles",
    "dmg",
    "msi",
    "nsis",
    "pkg",
    "appbundle",
    "verify-release",
];

/// Valid `--skip` values for the `release` command: every root hook lane
/// token ([`ROOT_HOOK_LANE_SKIPS`]) PLUS every pipeline stage/phase token
/// (`NON_PUBLISHER_RELEASE_SKIPS`) PLUS every publisher token (derived
/// from [`PublisherKind`]).
///
/// Skip tokens are stage names plus publisher names. Every publisher's skip
/// token is its canonical [`crate::Publisher::name`] / [`PublisherKind::token`]
/// (the same token `--publishers` keys on), so homebrew is `homebrew` and
/// chocolatey is `chocolatey` — there are no short aliases (`brew`/`choco`).
/// This keeps one denylist vocabulary across the `--skip` and `--publishers`
/// selectors, and the names are GoReleaser's `--skip` keys, so a single name
/// works on both tools.
///
/// Deriving the publisher half from [`PublisherKind::iter`] is what makes the
/// vocabulary drift-proof: a newly added publisher is automatically a valid
/// `--skip` token.
pub static VALID_RELEASE_SKIPS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    ROOT_HOOK_LANE_SKIPS
        .iter()
        .copied()
        .chain(NON_PUBLISHER_RELEASE_SKIPS.iter().copied())
        .chain(PublisherKind::iter().map(PublisherKind::token))
        .collect()
});

/// One entry in anodizer's canonical `--skip` / `--publishers` vocabulary,
/// emitted by `anodizer vocabulary` for machine consumers (the GitHub Action
/// derives its skip / publisher token sets from this instead of re-deriving
/// them in shell).
///
/// `is_publisher` marks the publisher tokens (the half of the vocabulary that
/// `--publishers` also accepts); `is_publish_stage` mirrors
/// [`PublisherKind::is_publish_stage`] for those, and is always `false` for
/// the non-publisher pipeline-stage tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ReleaseToken {
    /// The canonical lowercase token, exactly as `--skip` / `--publishers`
    /// key on it (e.g. `homebrew`, never `homebrew-cask`; `uploads`, never
    /// `upload`).
    pub token: &'static str,
    /// `true` for the publisher half of the vocabulary — the tokens
    /// `--publishers` also accepts. `false` for non-publisher stage tokens.
    pub is_publisher: bool,
    /// `true` when this is a publisher that fires its publish from a pipeline
    /// stage rather than the trait-dispatch chokepoint (see
    /// [`PublisherKind::is_publish_stage`]). Always `false` for non-publisher
    /// stage tokens.
    pub is_publish_stage: bool,
}

/// The full canonical `--skip` / `--publishers` vocabulary as structured
/// entries, derived entirely from [`ROOT_HOOK_LANE_SKIPS`],
/// `NON_PUBLISHER_RELEASE_SKIPS` and [`PublisherKind::iter`] — no
/// hand-maintained list. Adding a publisher variant, a hook lane, or a
/// non-publisher stage token updates this automatically.
///
/// The set of [`ReleaseToken::token`] values equals [`VALID_RELEASE_SKIPS`]
/// exactly (enforced by a by-construction test), so anodizer and its
/// consumers can never disagree on the legal token set.
pub fn release_skip_vocabulary() -> Vec<ReleaseToken> {
    ROOT_HOOK_LANE_SKIPS
        .iter()
        .chain(NON_PUBLISHER_RELEASE_SKIPS.iter())
        .map(|&token| ReleaseToken {
            token,
            is_publisher: false,
            is_publish_stage: false,
        })
        .chain(PublisherKind::iter().map(|k| ReleaseToken {
            token: k.token(),
            is_publisher: true,
            is_publish_stage: k.is_publish_stage(),
        }))
        .collect()
}

/// Non-lane `--skip` tokens for the `build` command: the gates `build`'s own
/// code consults.
///
/// `build` runs a fixed stage list rather than the release pipeline, so its
/// vocabulary is deliberately narrow — a token here must name something
/// `anodizer build` actually reads (`validate` gates config / git validation,
/// `sign` gates the binary-sign stage, `notarize` gates notarization).
const NON_LANE_BUILD_SKIPS: &[&str] = &["validate", "sign", "notarize"];

/// Valid `--skip` values for the `build` command: every root hook lane token
/// ([`ROOT_HOOK_LANE_SKIPS`]) PLUS the build-specific gates
/// (`NON_LANE_BUILD_SKIPS`).
///
/// The lane half is shared verbatim with [`VALID_RELEASE_SKIPS`] so a caller
/// holding one skip list can hand it to either command.
pub static VALID_BUILD_SKIPS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    ROOT_HOOK_LANE_SKIPS
        .iter()
        .copied()
        .chain(NON_LANE_BUILD_SKIPS.iter().copied())
        .collect()
});

/// Validate that all skip values are in the allowed set.
///
/// Returns `Ok(())` if all values are valid, or `Err` with a descriptive
/// message listing the invalid values and the full set of valid options.
pub fn validate_skip_values(skip: &[String], valid: &[&str]) -> Result<(), String> {
    let invalid: Vec<&str> = dedup_preserving_order(
        skip.iter()
            .map(|s| s.as_str())
            .filter(|s| !valid.contains(s)),
    );
    if invalid.is_empty() {
        Ok(())
    } else {
        // The combined skip vocabulary is `VALID_RELEASE_SKIPS ++ publisher
        // names`, which overlap (e.g. `homebrew`, `cargo` appear in both), so a
        // raw join prints each shared token twice. De-dup the hint — a consumer
        // (or the action's skip-token generator) reading "Valid options" should
        // see one clean vocabulary, not a confusing list with repeats.
        Err(format!(
            "{}: {}. Valid options: {}",
            crate::text::count_noun(
                invalid.len(),
                "invalid --skip value",
                "invalid --skip values"
            ),
            invalid.join(", "),
            dedup_preserving_order(valid.iter().copied()).join(", "),
        ))
    }
}

/// Collect an iterator of string slices, dropping later duplicates while keeping
/// first-seen order — used so the `--skip` error hint lists each valid token
/// once even though its source set unions overlapping vocabularies.
fn dedup_preserving_order<'a>(items: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    items.filter(|s| seen.insert(*s)).collect()
}

/// The custom publishers (`publishers:`), skipped by a `publish` entry.
pub const CUSTOM_PUBLISHERS: &str = "custom publishers";

/// The milestone close (`milestones[].close`), skipped by a `publish` entry.
pub const MILESTONE_CLOSE: &str = "milestone close";

/// What one skip entry skips beside its own name. A run-wide `--skip`, the
/// `--workspace` overlay's list, the entries every workspace lists and one
/// workspace's list read crate by crate all go through
/// [`skip_entry_covers`], so `skip: [publish]` in a workspace skips what
/// `--skip=publish` skips.
///
/// `verify-release` is not implied by `publish`: the release stage still
/// creates the GitHub release, which verify-release checks, and its landing
/// checks read only the publishers that ran. The post-publish checks run
/// inside each publisher, so a skipped publisher runs none.
pub const SKIP_IMPLICATIONS: &[(&str, &[&str])] = &[
    ("publish", &["announce", CUSTOM_PUBLISHERS, MILESTONE_CLOSE]),
    ("release", &["github-release"]),
];

/// Whether the skip entry `listed` skips `name`: the same name, or a name
/// [`SKIP_IMPLICATIONS`] lists under it.
pub fn skip_entry_covers(listed: &str, name: &str) -> bool {
    listed == name
        || SKIP_IMPLICATIONS
            .iter()
            .any(|(entry, implied)| *entry == listed && implied.contains(&name))
}

/// Whether a workspace's `skip:` entry `token` is honoured crate by crate in
/// a run that spans several workspaces (no `--workspace` overlay): the
/// release, publish and announce stages and every publisher run per crate
/// and read the crate's workspace list; every other stage acts on the whole
/// run at once and reads only the run's `--skip`.
pub fn workspace_skip_applies_per_crate(token: &str) -> bool {
    [
        "release",
        "publish",
        "announce",
        "blob",
        "snapcraft-publish",
    ]
    .contains(&token)
        || PublisherKind::iter().any(|k| !k.is_publish_stage() && k.token() == token)
}

impl Context {
    /// Whether `stage_name` (or a publisher name — the skip list is unified) is
    /// in the operator's `--skip` denylist, itself or through an entry that
    /// implies it ([`skip_entry_covers`]).
    pub fn should_skip(&self, stage_name: &str) -> bool {
        self.options
            .skip_stages
            .iter()
            .any(|s| skip_entry_covers(s, stage_name))
    }

    /// Why `stage_name` does not run for `crate_name` when the workspace
    /// declaring the crate lists it in its `skip:`, or `None`. A run that
    /// spans several workspaces applies no overlay, so each workspace's list
    /// is read per crate here; after an overlay the list is in the run's
    /// `--skip` set ([`Self::should_skip`]) and this is `None`. An entry
    /// skips what [`skip_entry_covers`] says it does, as on `--skip`.
    pub fn workspace_skip_reason(&self, crate_name: &str, stage_name: &str) -> Option<String> {
        let ws = self.config.workspace_declaring(crate_name)?;
        let listed = ws.skip.iter().find(|s| skip_entry_covers(s, stage_name))?;
        Some(format!(
            "skipped {stage_name} for crate '{crate_name}' — workspace '{}' skips {listed}",
            ws.name
        ))
    }

    /// Whether the named publisher is excluded from this run by operator
    /// selection. Combines the two selectors the publish dispatch consults
    /// before running any publisher:
    ///
    /// - `--skip` (`skip_stages`, the UNIFIED denylist holding stage names
    ///   AND publisher names) ALWAYS wins: a publisher named there is
    ///   deselected regardless of any allowlist.
    /// - `--publishers` (`publisher_allowlist`): an EMPTY allowlist deselects
    ///   nothing (every publisher runs); a NON-EMPTY allowlist deselects every
    ///   publisher not listed in it.
    ///
    /// Returns `true` when the publisher should be reported
    /// [`crate::publish_report::SkipReason::Deselected`] instead of dispatched.
    pub fn publisher_deselected(&self, name: &str) -> bool {
        self.should_skip(name)
            || (!self.options.publisher_allowlist.is_empty()
                && !self.options.publisher_allowlist.iter().any(|s| s == name))
    }

    /// Whether ANY of the named publishers survives the operator-selection
    /// filter — the positive dual of [`Self::publisher_deselected`] over a
    /// set. One helper for both registers ("is any consumer selected?" and
    /// its negation "are all consumers deselected?") so callers never
    /// hand-roll De Morgan twins that can drift apart.
    pub fn any_publisher_selected(&self, names: &[&str]) -> bool {
        names.iter().any(|n| !self.publisher_deselected(n))
    }
    /// Print [`Self::deselected_reason`] for `name` on `log`, once per run
    /// for each distinct line: the publish dispatch and the stage that runs
    /// the same publisher outside it (github-release, blob, snapcraft) both
    /// reach a deselected publisher, and one skip is one line.
    ///
    /// A name the run's `--skip` holds only through an entry implying it
    /// ([`SKIP_IMPLICATIONS`]) prints nothing when the config has nothing
    /// for it to skip ([`Self::implied_entry_configured`]): `--skip=publish`
    /// on a config with no `announce:` block says nothing about announce.
    pub fn report_deselected(&self, log: &crate::log::StageLogger, name: &str) {
        if self.skipped_only_by_implication(name) && !self.implied_entry_configured(name) {
            return;
        }
        self.report_skip_once(log, &self.deselected_reason(name));
    }

    /// Whether `name` is in the run's skip set only through an entry that
    /// implies it: no entry names it, and an entry of [`SKIP_IMPLICATIONS`]
    /// covers it. The run's skip set holds the operator's `--skip` and every
    /// entry a workspace's `skip:` put there ([`Self::workspace_skipped`],
    /// [`ContextOptions::workspace_run_skip`]), so a workspace's `publish`
    /// implies announce exactly as `--skip=publish` does.
    fn skipped_only_by_implication(&self, name: &str) -> bool {
        let skips = &self.options.skip_stages;
        !skips.iter().any(|s| s == name) && skips.iter().any(|s| skip_entry_covers(s, name))
    }

    /// Whether the config holds anything for an implied entry to skip:
    /// an `announce:` block, a custom `publishers:` entry, a `milestones:`
    /// block, a selected crate's own `release:` block
    /// ([`crate::crate_scope::configured_release_crates`], the answer the
    /// after lanes read too). Any other name counts as configured.
    pub fn implied_entry_configured(&self, name: &str) -> bool {
        let config = &self.config;
        match name {
            "announce" => config.announce.is_some(),
            CUSTOM_PUBLISHERS => config.publishers.as_ref().is_some_and(|p| !p.is_empty()),
            MILESTONE_CLOSE => config.milestones.as_ref().is_some_and(|m| !m.is_empty()),
            "github-release" => {
                !crate::crate_scope::configured_release_crates(self, None).is_empty()
            }
            _ => true,
        }
    }

    /// Print the skip line `line` on `log` the first time this run reports
    /// it. Several steps reach one skip (preflight and the milestone close,
    /// the announce render check and the announce stage, the publish
    /// dispatch and a stage running the same publisher), and one skip is one
    /// line.
    pub fn report_skip_once(&self, log: &crate::log::StageLogger, line: &str) {
        if self.claim_once(&format!("skip-line:{line}")) {
            log.status(line);
        }
    }

    /// A distinguished, operator-facing summary line for a deselected
    /// publisher, naming WHICH selector excluded it so the operator can fix
    /// their command. `--skip` always wins, so it is tested first: a publisher
    /// named in both selectors reports the denylist cause.
    ///
    /// Shared by the dispatch chokepoint and the out-of-dispatch publish
    /// stages (blob / snapcraft-publish / docker / docker-sign / announce) so the
    /// "skipped X — excluded via --skip" / "… — not in --publishers allowlist"
    /// wording is identical everywhere a publisher is deselected. A name the
    /// run's `--skip` holds only through an entry implying it
    /// ([`SKIP_IMPLICATIONS`]) names that entry: `skipped github-release —
    /// implied by --skip=release`. A publisher
    /// the workspace of the crate in scope lists in its `skip:` names that
    /// workspace instead ([`Self::workspace_skipped`]), and so does one a
    /// workspace's list put in the run's `--skip` set
    /// ([`ContextOptions::workspace_run_skip`]). Call only when
    /// [`Self::publisher_deselected`] is `true`.
    pub fn deselected_reason(&self, name: &str) -> String {
        if let Some(reason) = self
            .workspace_skipped(name)
            .or_else(|| self.options.workspace_run_skip.reason(name))
        {
            return reason;
        }
        if !self.options.skip_stages.iter().any(|s| s == name)
            && let Some(entry) = self
                .options
                .skip_stages
                .iter()
                .find(|s| skip_entry_covers(s, name))
        {
            return format!("skipped {name} — implied by --skip={entry}");
        }
        let reason = if self.should_skip(name) {
            "excluded via --skip"
        } else {
            "not in --publishers allowlist"
        };
        format!("skipped {name} — {reason}")
    }

    /// Why `name` does not run when the run's `--skip` holds it only because
    /// the workspace of the crate the publishing stages act for lists it
    /// ([`Self::workspace_skip`]), or `None`. A name the run's own `--skip`
    /// holds is the operator's choice and is reported as such.
    pub fn workspace_skipped(&self, name: &str) -> Option<String> {
        let applied = self.workspace_skip.as_ref()?;
        if !applied.tokens.iter().any(|t| skip_entry_covers(t, name)) {
            return None;
        }
        self.workspace_skip_reason(&applied.crate_name, name)
    }

    /// The [`SkipReason`](crate::publish_report::SkipReason) a deselected
    /// publisher records: `WorkspaceSkipped` when the workspace of the crate
    /// in scope listed it ([`Self::workspace_skipped`]) or a workspace's list
    /// put it in the run's `--skip` set, else `Deselected`.
    /// Call only when [`Self::publisher_deselected`] is `true`.
    pub fn deselected_skip_reason(&self, name: &str) -> crate::publish_report::SkipReason {
        if self.workspace_skipped(name).is_some()
            || self.options.workspace_run_skip.reason(name).is_some()
        {
            crate::publish_report::SkipReason::WorkspaceSkipped
        } else {
            crate::publish_report::SkipReason::Deselected
        }
    }

    /// The crate a deselected publisher's row records: the publish pass's,
    /// else the crate whose workspace's `skip:` deselected it.
    pub fn deselected_crate(&self, name: &str) -> Option<String> {
        crate::crate_scope::publish_pass_crate(self).or_else(|| {
            self.workspace_skipped(name)
                .and(self.workspace_skip.as_ref().map(|w| w.crate_name.clone()))
        })
    }

    /// Check whether "validate" is in the skip list.
    pub fn skip_validate(&self) -> bool {
        self.should_skip("validate")
    }
}
