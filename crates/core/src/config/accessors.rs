use super::*;

impl Config {
    /// The checksum algorithm `crate_cfg`'s checksums are made with: its
    /// own `checksum.algorithm`, else `defaults.checksum.algorithm`, else
    /// [`super::ChecksumConfig::DEFAULT_ALGORITHM`].
    pub fn checksum_algorithm_of<'a>(&'a self, crate_cfg: &'a super::CrateConfig) -> &'a str {
        crate_cfg
            .checksum
            .as_ref()
            .and_then(|c| c.algorithm.as_deref())
            .or_else(|| {
                self.defaults
                    .as_ref()
                    .and_then(|d| d.checksum.as_ref())
                    .and_then(|c| c.algorithm.as_deref())
            })
            .unwrap_or(super::ChecksumConfig::DEFAULT_ALGORITHM)
    }

    /// The full crate universe: top-level `crates` plus every
    /// `workspaces[].crates` entry, deduplicated by name (first-seen wins,
    /// so a top-level entry shadows a same-named workspace entry).
    ///
    /// Single source of the read-only "all crates that can carry per-crate
    /// config" listing. Publisher registration, required/retain gate
    /// collapsing, per-crate dispatch, requirement derivation,
    /// `--crate`/`--all` selection, tool-need detection, artifact guards,
    /// and default-naming decisions must all resolve through this walker so
    /// a workspace-only crate carrying a publisher block is either visible
    /// everywhere or nowhere — a consumer iterating `config.crates`
    /// directly silently excludes workspace crates and hides their
    /// publishes. Only two shapes may keep a raw chained iteration: mutation
    /// passes (`&mut` access — this walker hands out shared borrows) and
    /// validation/diagnostics that must see every entry as written,
    /// including the shadowed duplicates this walker dedups away.
    pub fn crate_universe(&self) -> Vec<&CrateConfig> {
        self.crate_universe_walk().0
    }

    /// The crates a run acts on: [`Self::crate_universe`] narrowed by the
    /// run's `--crate` selection.
    ///
    /// An EMPTY `selected` means every crate — that is what a single-crate or
    /// lockstep run passes, and what `--all` resolves to. Every stage and
    /// publisher that dispatches per crate answers the question here, so a
    /// change to what `--crate` selects (by name today) reaches all of them
    /// at once.
    pub fn selected_crates(&self, selected: &[String]) -> Vec<&CrateConfig> {
        self.crate_universe()
            .into_iter()
            .filter(|c| crate_is_selected(selected, &c.name))
            .collect()
    }

    /// Whether more than one crate of [`Self::crate_universe`] produces the
    /// artifact `produces` answers for. A stage that finds several names each
    /// crate's artifact after the crate (`ProjectName` rebound to the crate's
    /// name), so two crates' default names stay distinct.
    ///
    /// The `--crate` selection is not read: `release --crate app` names app's
    /// archive and installers as the run of every crate does, so a release
    /// that crates of one tag fill in separate runs holds the same names.
    ///
    /// When the universe holds one producing crate, a crate of
    /// [`Self::repository_universe`] that produces the artifact and releases
    /// into the same release (the same repository and tag family) counts too,
    /// so `release --workspace ws2` names its archive as a run over both
    /// workspaces would.
    pub fn several_crates_produce(&self, produces: impl Fn(&CrateConfig) -> bool) -> bool {
        let mut producing = self.crate_universe().into_iter().filter(|c| produces(c));
        let Some(only) = producing.next() else {
            return false;
        };
        if producing.next().is_some() {
            return true;
        }
        self.repository_universe()
            .into_iter()
            .any(|c| c.name != only.name && shares_one_release(only, c) && produces(c))
    }

    /// Borrow a crate by name from [`Self::crate_universe`] (top-level wins
    /// on a name collision). The single by-name lookup every consumer must
    /// use — a `config.crates.iter().find(...)` cannot see workspace-only
    /// crates.
    pub fn find_crate(&self, name: &str) -> Option<&CrateConfig> {
        self.crate_universe().into_iter().find(|c| c.name == name)
    }

    /// The workspace whose `crates:` list declares `name`, or `None` when the
    /// name is a top-level crate (a top-level entry shadows a same-named
    /// workspace entry, as in [`Self::crate_universe`]) or is unknown. After a
    /// workspace overlay the run's own crates are top-level, so this is
    /// `None` for them and the overlay's `skip:` list is already in the run's
    /// `--skip`; a crate of a sibling workspace is read from the record the
    /// overlay kept ([`Config::repository_workspaces`]), so its `skip:` reads
    /// the same in every run shape.
    pub fn workspace_declaring(&self, name: &str) -> Option<&WorkspaceConfig> {
        if self.crates.iter().any(|c| c.name == name) {
            return None;
        }
        self.workspaces
            .iter()
            .flatten()
            .chain(self.repository_workspaces.iter().flatten())
            .find(|ws| ws.crates.iter().any(|c| c.name == name))
    }

    /// The workspace the repository declares `crate_name` in, whatever this
    /// run's `--workspace` overlay did: [`Self::workspace_declaring`], else
    /// the record the overlay kept ([`Config::repository_workspaces`]) for a
    /// crate the overlay made top-level. `None` for a crate the config
    /// itself lists at the top level.
    pub fn repository_workspace_of(&self, crate_name: &str) -> Option<&WorkspaceConfig> {
        self.workspace_declaring(crate_name).or_else(|| {
            self.repository_workspaces
                .iter()
                .flatten()
                .find(|ws| ws.crates.iter().any(|c| c.name == crate_name))
        })
    }

    /// The `skip:` list of the workspace declaring `crate_name`
    /// ([`Self::workspace_declaring`]), empty for a top-level crate.
    pub fn workspace_skip_for(&self, crate_name: &str) -> &[String] {
        self.workspace_declaring(crate_name)
            .map(|ws| ws.skip.as_slice())
            .unwrap_or_default()
    }

    /// Whether the run's crates tag their own versions: more than one crate
    /// in [`Self::crate_universe`], under more than one tag family.
    pub fn crates_tag_separately(&self) -> bool {
        let universe = self.crate_universe();
        let mut families: Vec<String> = universe.iter().map(|c| c.tag_family_template()).collect();
        families.sort();
        families.dedup();
        universe.len() > 1 && families.len() > 1
    }

    /// The `skip:` entries every crate of the config inherits from its
    /// workspace, in the first workspace's order: empty when a crate is
    /// top-level. A run that applies no overlay skips these for the whole
    /// run, as `--workspace` would for each of the workspaces.
    pub fn workspace_skip_shared(&self) -> Vec<String> {
        let mut lists = self.crate_universe().into_iter().map(|c| {
            self.workspace_declaring(&c.name)
                .map(|ws| ws.skip.as_slice())
        });
        let Some(Some(first)) = lists.next() else {
            return Vec::new();
        };
        let rest: Option<Vec<&[String]>> = lists.collect();
        let Some(rest) = rest else {
            return Vec::new();
        };
        first
            .iter()
            .filter(|t| rest.iter().all(|l| l.contains(t)))
            .cloned()
            .collect()
    }

    /// Operator-facing warnings for crate-name collisions in the universe
    /// where the colliding entries disagree on `path` — almost certainly a
    /// config mistake (two distinct crates sharing a name). The legitimate
    /// duplicate (the same crate referenced from both top-level and a
    /// workspace) dedups silently. Emitted by the publish stage at entry so
    /// the warning appears once per run.
    pub fn crate_universe_collision_warnings(&self) -> Vec<String> {
        self.crate_universe_walk().1
    }

    /// The one iteration both [`Self::crate_universe`] and
    /// [`Self::crate_universe_collision_warnings`] derive from, so the
    /// merge/dedup policy and its diagnostics cannot diverge.
    fn crate_universe_walk(&self) -> (Vec<&CrateConfig>, Vec<String>) {
        let mut out: Vec<&CrateConfig> = self.crates.iter().collect();
        let mut warnings = Vec::new();
        for ws in self.workspaces.iter().flatten() {
            for c in &ws.crates {
                if let Some(existing) = out.iter().find(|e| e.name == c.name) {
                    if existing.path != c.path {
                        warnings.push(format!(
                            "workspace '{}' crate '{}' path '{}' shadowed by \
                             prior entry with path '{}'; workspace entry dropped (name \
                             collision with different paths — likely a config mistake)",
                            ws.name, c.name, c.path, existing.path
                        ));
                    }
                    continue;
                }
                out.push(c);
            }
        }
        (out, warnings)
    }

    /// `changelog.expand_squash_merges`, false when unset.
    pub fn expand_squash_merges(&self) -> bool {
        self.changelog
            .as_ref()
            .and_then(|c| c.expand_squash_merges)
            .unwrap_or(false)
    }

    /// Whether the configured crate universe creates more than one tag family
    /// — the per-crate shape, as opposed to single-crate or lockstep, where
    /// every crate shares one `tag_template`.
    pub fn mints_multiple_tag_families(&self) -> bool {
        let mut seen: Vec<String> = Vec::new();
        for c in self.crate_universe() {
            let tmpl = c.tag_family_template();
            if !seen.contains(&tmpl) {
                seen.push(tmpl);
                if seen.len() > 1 {
                    return true;
                }
            }
        }
        false
    }

    /// Every configured tag family EXCEPT `own_template`, deduped — the sibling
    /// set a family matcher needs so a narrower family reclaims the tags a broader
    /// one would otherwise swallow.
    ///
    /// Keyed by TEMPLATE; the crate name plays no part: a caller holding a resolved family (a
    /// nightly base taken from a sibling track, a previous-tag look-back) has no
    /// crate name to key on, and `excluded_sibling_prefixes` only ever keeps
    /// strictly-longer prefixes, so a sibling that shares this family contributes
    /// nothing either way.
    ///
    /// Read from [`Config::repository_universe`]: the tags of a workspace the
    /// overlay left out are still in the repository, so a run narrowed to one
    /// workspace still hands them to their own family.
    pub fn sibling_tag_families_of(&self, own_template: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for c in self.repository_universe() {
            let tmpl = c.tag_family_template();
            if tmpl != own_template && !out.contains(&tmpl) {
                out.push(tmpl);
            }
        }
        out
    }

    /// The tag prefix a repository releasing as one unit uses when the operator
    /// names none.
    pub const DEFAULT_TAG_PREFIX: &str = "v";

    /// The prefix the repo-level tagging path prepends to a version: an explicit
    /// `tag.tag_prefix`, else the canonical `v`. The one answer `tag`, `changelog`
    /// and the derived tag family all read.
    pub fn repo_tag_prefix(&self) -> &str {
        self.tag
            .as_ref()
            .and_then(|t| t.tag_prefix.as_deref())
            .unwrap_or(Self::DEFAULT_TAG_PREFIX)
    }

    /// Return the monorepo tag prefix, if configured.
    ///
    /// Shorthand for `config.monorepo.as_ref().and_then(|m| m.tag_prefix.as_deref())`.
    pub fn monorepo_tag_prefix(&self) -> Option<&str> {
        self.monorepo.as_ref().and_then(|m| m.tag_prefix.as_deref())
    }

    /// Return the monorepo working directory, if configured.
    ///
    /// Shorthand for `config.monorepo.as_ref().and_then(|m| m.dir.as_deref())`.
    pub fn monorepo_dir(&self) -> Option<&str> {
        self.monorepo.as_ref().and_then(|m| m.dir.as_deref())
    }

    /// The build targets compiled when neither a per-build `targets` nor
    /// `defaults.targets` is set: `defaults.targets` (when non-empty), else the
    /// canonical `DEFAULT_TARGETS`. Single source of truth for the target-set
    /// fallback — every target enumeration MUST resolve through this, so no copy of the
    /// fallback can diverge.
    pub fn effective_default_targets(&self) -> Vec<String> {
        self.defaults
            .as_ref()
            .and_then(|d| d.targets.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| {
                crate::target::DEFAULT_TARGETS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect()
            })
    }

    /// The cross-compilation strategy applied to a crate that does not set its
    /// own `cross:` — `defaults.cross`, else `Auto`. SSOT for the per-crate
    /// strategy fallback.
    pub fn default_cross_strategy(&self) -> CrossStrategy {
        self.defaults
            .as_ref()
            .and_then(|d| d.cross.clone())
            .unwrap_or(CrossStrategy::Auto)
    }

    // Project metadata defaulting helpers
    //
    // Publishers that expose homepage/license/description/maintainer fields
    // fall back to these when their own field is unset, so a project only
    // needs to declare metadata once. Resolution precedence (highest first):
    //
    //   1. the per-publisher override (the publisher's own config field)
    //   2. a hand-written top-level `metadata:` YAML field
    //   3. the value derived from the crate's `Cargo.toml [package]` table
    //      (populated by `populate_derived_metadata`)
    //
    // Steps 1 is enforced by the publisher's `or_else(|| cfg.meta_*_for(..))`
    // chain; steps 2-3 are enforced inside the `meta_*_for` accessors. A
    // publisher that knows which crate it is publishing for should call the
    // crate-aware `meta_*_for(crate_name)` variant so workspace/per-crate
    // configs resolve each crate's OWN Cargo.toml metadata. The crate-agnostic
    // `meta_*` variants resolve the top-level `metadata:` block only (no
    // Cargo.toml fallback) and exist for truly project-level callers.

    /// Per-crate derived metadata for `crate_name`, if `Cargo.toml` supplied any.
    fn derived_for(&self, crate_name: &str) -> Option<&MetadataConfig> {
        self.derived_metadata.get(crate_name)
    }

    /// Name of the primary crate (first declared `crates:` entry, else the
    /// first workspace crate). Used as the metadata-derivation source and
    /// crate-name fallback for project-level publishers (e.g. top-level
    /// `homebrew_casks:`, `npms:`) that are not bound to a single crate.
    pub fn primary_crate_name(&self) -> Option<&str> {
        self.crate_universe().first().map(|c| c.name.as_str())
    }

    /// The crate whose release ships the repository-level artifacts (the
    /// source archive, SBOMs, the source RPM, install scripts, templated
    /// files): the first crate in the universe carrying a `release:` block,
    /// else the primary crate, else `project_name`.
    ///
    /// The release stage uploads `by_kind_and_crate` per crate with a
    /// `release:` block and stamps download URLs on that crate's artifacts
    /// only, so an artifact registered under a `project_name` that names no
    /// such crate is neither uploaded nor given a URL.
    ///
    /// The owner is read from the repository's universe
    /// ([`Self::repository_universe`]), so a run a workspace overlay scoped
    /// to a sibling workspace never claims the repository.
    pub fn release_owner_crate_name(&self) -> &str {
        let universe = self.repository_universe();
        universe
            .iter()
            .find(|c| c.release.is_some())
            .or_else(|| universe.first())
            .map(|c| c.name.as_str())
            .unwrap_or(&self.project_name)
    }

    /// The release block of the repository: the release owner's resolved
    /// block (the top-level `release:` folded in at load), else the
    /// top-level block for a config with no crate carrying one.
    pub fn owner_release(&self) -> Option<&crate::config::ReleaseConfig> {
        let owner = self.release_owner_crate_name();
        self.repository_universe()
            .into_iter()
            .find(|c| c.name == owner)
            .and_then(|c| c.release.as_ref())
            .or(self.release.as_ref())
    }

    /// Every crate of the repository: the universe a workspace overlay
    /// recorded ([`Config::repository_crates`]) before it narrowed
    /// `crates`, else [`Self::crate_universe`].
    pub fn repository_universe(&self) -> Vec<&CrateConfig> {
        match &self.repository_crates {
            Some(crates) => crates.iter().collect(),
            None => self.crate_universe(),
        }
    }

    /// Record the repository's universe and its workspaces before a
    /// workspace overlay narrows `crates` and clears `workspaces`. A second
    /// overlay keeps the first record.
    pub fn record_repository_crates(&mut self) {
        if self.repository_crates.is_none() {
            self.repository_crates = Some(self.crate_universe().into_iter().cloned().collect());
        }
        if self.repository_workspaces.is_none()
            && let Some(workspaces) = &self.workspaces
        {
            let top_level: Vec<&str> = self.crates.iter().map(|c| c.name.as_str()).collect();
            let mut recorded = workspaces.clone();
            for ws in &mut recorded {
                ws.crates.retain(|c| !top_level.contains(&c.name.as_str()));
            }
            self.repository_workspaces = Some(recorded);
        }
    }

    /// Whether `crate_name`'s release repository also receives the releases
    /// of another tag family in this repository: two crates whose
    /// `release.github` names the same repository (both unset counts as the
    /// same, the `origin` remote) and whose tag families differ. Read from
    /// [`Self::repository_universe`], so a per-crate run scoped to one
    /// workspace still sees its siblings.
    pub fn shares_release_repository(&self, crate_name: &str) -> bool {
        let universe = self.repository_universe();
        let Some(own) = universe
            .iter()
            .find(|c| c.name == crate_name && c.release.is_some())
        else {
            return false;
        };
        let repo = |c: &CrateConfig| {
            c.release
                .as_ref()
                .and_then(|r| r.github.as_ref())
                .map(|g| (g.owner.clone(), g.name.clone()))
        };
        let own_repo = repo(own);
        let own_family = own.tag_family_template();
        universe.iter().any(|c| {
            c.name != crate_name
                && c.release.is_some()
                && repo(c) == own_repo
                && c.tag_family_template() != own_family
        })
    }

    /// Whether a run over `selected` (the `--crate` selection, empty for
    /// every crate) produces the repository-level artifacts: the release
    /// owner ([`Self::release_owner_crate_name`]) is one of the crates it
    /// acts on, or the config names no crate at all. A per-crate run for
    /// another crate builds and registers none of them, since they would
    /// carry the project name with that crate's version on that crate's
    /// release.
    pub fn runs_repository_level_artifacts(&self, selected: &[String]) -> bool {
        if self.crate_universe().is_empty() {
            return true;
        }
        let owner = self.release_owner_crate_name();
        self.selected_crates(selected)
            .iter()
            .any(|c| c.name == owner)
    }

    /// Project homepage: top-level `metadata.homepage` wins, else the primary
    /// crate's `Cargo.toml`-derived homepage. For project-level publishers
    /// (top-level casks) with no owning crate.
    pub fn meta_homepage_project(&self) -> Option<&str> {
        self.meta_homepage()
            .or_else(|| self.meta_homepage_for(self.primary_crate_name()?))
    }

    /// Project description: top-level `metadata.description` wins, else the
    /// primary crate's `Cargo.toml`-derived description.
    pub fn meta_description_project(&self) -> Option<&str> {
        self.meta_description()
            .or_else(|| self.meta_description_for(self.primary_crate_name()?))
    }

    /// Project source-repository URL: top-level `metadata.repository` wins, else
    /// the primary crate's `Cargo.toml`-derived repository. Backs the
    /// `{{ Metadata.Repository }}` template var.
    pub fn meta_repository_project(&self) -> Option<&str> {
        self.meta_repository()
            .or_else(|| self.meta_repository_for(self.primary_crate_name()?))
    }

    /// Project license: top-level `metadata.license` wins, else the primary
    /// crate's `Cargo.toml`-derived license. For the `{{ Metadata.License }}`
    /// template var and project-level publishers with no owning crate.
    pub fn meta_license_project(&self) -> Option<&str> {
        self.meta_license()
            .or_else(|| self.meta_license_for(self.primary_crate_name()?))
    }

    /// Project documentation URL: top-level `metadata.documentation` wins, else
    /// the primary crate's `Cargo.toml`-derived documentation URL.
    pub fn meta_documentation_project(&self) -> Option<&str> {
        self.meta_documentation()
            .or_else(|| self.meta_documentation_for(self.primary_crate_name()?))
    }

    /// Project homepage from `metadata.homepage` (top-level YAML only).
    pub fn meta_homepage(&self) -> Option<&str> {
        self.metadata.as_ref().and_then(|m| m.homepage.as_deref())
    }

    /// Project license from `metadata.license` (top-level YAML only).
    pub fn meta_license(&self) -> Option<&str> {
        self.metadata.as_ref().and_then(|m| m.license.as_deref())
    }

    /// Project source-repository URL from `metadata.repository` (top-level YAML only).
    pub fn meta_repository(&self) -> Option<&str> {
        self.metadata.as_ref().and_then(|m| m.repository.as_deref())
    }

    /// Project description from `metadata.description` (top-level YAML only).
    pub fn meta_description(&self) -> Option<&str> {
        self.metadata
            .as_ref()
            .and_then(|m| m.description.as_deref())
    }

    /// Project documentation URL from `metadata.documentation` (top-level YAML only).
    pub fn meta_documentation(&self) -> Option<&str> {
        self.metadata
            .as_ref()
            .and_then(|m| m.documentation.as_deref())
    }

    /// Project maintainers from `metadata.maintainers` (top-level YAML only).
    pub fn meta_maintainers(&self) -> &[String] {
        self.metadata
            .as_ref()
            .and_then(|m| m.maintainers.as_deref())
            .unwrap_or(&[])
    }

    /// First maintainer as `Name <email>` or just `Name` (publisher convention).
    /// Returns None when no maintainers are configured.
    pub fn meta_first_maintainer(&self) -> Option<&str> {
        self.meta_maintainers().first().map(|s| s.as_str())
    }

    /// Whether `crate_name` took release `field` from the top-level
    /// `release:` block rather than its own.
    pub fn release_taken_from_top_level(&self, crate_name: &str, field: &str) -> bool {
        self.release_from_top_level
            .get(crate_name)
            .is_some_and(|fields| fields.contains(field))
    }

    /// Homepage for `crate_name`: top-level `metadata.homepage` wins, else the
    /// value derived from the crate's `Cargo.toml [package]`.
    pub fn meta_homepage_for(&self, crate_name: &str) -> Option<&str> {
        self.meta_homepage()
            .or_else(|| self.derived_for(crate_name)?.homepage.as_deref())
    }

    /// License for `crate_name`: top-level `metadata.license` wins, else the
    /// crate's `Cargo.toml [package].license` (never synthesised from
    /// `license-file`).
    pub fn meta_license_for(&self, crate_name: &str) -> Option<&str> {
        self.meta_license()
            .or_else(|| self.derived_for(crate_name)?.license.as_deref())
    }

    /// Source-repository URL for `crate_name`: top-level `metadata.repository`
    /// wins, else the crate's `Cargo.toml [package].repository`. Feeds the npm
    /// `package.json` `repository` field so npm provenance validation (which
    /// matches it against the OIDC-claimed repository) passes without requiring
    /// the operator to restate the URL in the publisher config.
    pub fn meta_repository_for(&self, crate_name: &str) -> Option<&str> {
        self.meta_repository()
            .or_else(|| self.derived_for(crate_name)?.repository.as_deref())
    }

    /// Description for `crate_name`: top-level `metadata.description` wins, else
    /// the crate's `Cargo.toml [package].description`.
    pub fn meta_description_for(&self, crate_name: &str) -> Option<&str> {
        self.meta_description()
            .or_else(|| self.derived_for(crate_name)?.description.as_deref())
    }

    /// Documentation URL for `crate_name`: top-level `metadata.documentation`
    /// wins, else the crate's `Cargo.toml [package].documentation`.
    pub fn meta_documentation_for(&self, crate_name: &str) -> Option<&str> {
        self.meta_documentation()
            .or_else(|| self.derived_for(crate_name)?.documentation.as_deref())
    }

    /// Maintainers for `crate_name`: top-level `metadata.maintainers` wins
    /// (when non-empty), else the crate's `Cargo.toml [package].authors`.
    pub fn meta_maintainers_for(&self, crate_name: &str) -> &[String] {
        let top = self.meta_maintainers();
        if !top.is_empty() {
            return top;
        }
        self.derived_for(crate_name)
            .and_then(|m| m.maintainers.as_deref())
            .unwrap_or(&[])
    }

    /// First maintainer for `crate_name` as `Name <email>` or just `Name`.
    pub fn meta_first_maintainer_for(&self, crate_name: &str) -> Option<&str> {
        self.meta_maintainers_for(crate_name)
            .first()
            .map(|s| s.as_str())
    }

    /// Vendor / distributing-entity name for `crate_name`: the first
    /// maintainer with any `<email>` suffix stripped (e.g.
    /// `"Ada Lovelace <ada@x>"` → `"Ada Lovelace"`). `None` when no maintainer
    /// is derivable or the result is empty, so a Vendor field is never emitted
    /// blank. Reused by the rpm/deb Vendor and the OCI image `vendor` label.
    pub fn meta_vendor_for(&self, crate_name: &str) -> Option<String> {
        self.meta_first_maintainer_for(crate_name)
            .and_then(maintainer_name_only)
    }

    /// Populate [`Config::derived_metadata`] by reading each crate's
    /// `Cargo.toml [package]` table (description / license / homepage /
    /// authors), so publishers resolve a plain Rust project's metadata without
    /// requiring a top-level `metadata:` YAML block.
    ///
    /// Covers every crate the config knows about: top-level `crates:` plus
    /// every `workspaces[].crates[]`, so single-crate, workspace-lockstep, and
    /// per-crate configs all populate. Each crate is read from
    /// `<crate.path>/Cargo.toml` relative to `base_dir` (the directory the
    /// config was loaded from / the monorepo working directory).
    ///
    /// Idempotent and non-destructive: only fills entries; existing
    /// `derived_metadata` keys are overwritten with a fresh read. Crates whose
    /// `Cargo.toml` is missing or supplies nothing contribute an all-`None`
    /// entry (harmless — the accessors treat it as "no value").
    pub fn populate_derived_metadata(&mut self, base_dir: &std::path::Path) {
        let crate_paths: Vec<(String, String)> = self
            .crate_universe()
            .into_iter()
            .map(|c| (c.name.clone(), c.path.clone()))
            .collect();
        for (name, path) in crate_paths {
            let crate_dir = base_dir.join(&path);
            let derived = derive_metadata_from_cargo_toml(&crate_dir);
            self.derived_metadata.insert(name, derived);
        }
    }

    /// Fill `tag_template` for every crate that omits one, from the tag family the
    /// repository as a whole releases under.
    ///
    /// `anodizer tag` cuts one repo-level tag — `tag.tag_prefix` (default `v`) plus
    /// the version — whenever the workspace releases as one unit. Left unfilled,
    /// each crate's `tag_family_template()` answers `<name>-v{{ Version }}`
    /// instead, so the release stage creates the release on a tag `tag` never cut
    /// and crate selection matches nothing. Deriving it here gives `tag`, crate
    /// selection, `bump`, `changelog` and the release stage one value to read.
    ///
    /// A crate that names its own `tag_template` (directly or through
    /// `defaults.crates.tag_template`) is never touched, and nothing is derived for
    /// a config declaring `workspaces:` — that block is an explicit statement that
    /// the repository releases several tracks, so the per-crate `<name>-v` families
    /// are what keeps them apart.
    ///
    /// Run after `defaults_merge::apply_defaults`, so an explicit
    /// `defaults.crates.tag_template` has already been applied. Records the family in
    /// `derived_tag_template` when at least one crate was filled.
    pub fn populate_derived_tag_templates(&mut self, base_dir: &std::path::Path) {
        if self.workspaces.as_ref().is_some_and(|w| !w.is_empty()) {
            return;
        }
        let Some(prefix) = self.derived_repo_tag_prefix(base_dir) else {
            return;
        };
        let template = format!("{prefix}{{{{ Version }}}}");
        let mut filled = false;
        for c in self.crates.iter_mut() {
            // Empty-as-unset, the same predicate `tag_family_template` reads
            // with: a crate written as `tag_template: ""` would otherwise skip
            // every rung and fall to the per-crate `<name>-v` family while its
            // siblings share the repo one.
            if c.tag_template.as_deref().is_none_or(str::is_empty) {
                c.tag_template = Some(template.clone());
                filled = true;
            }
        }
        if filled {
            self.derived_tag_template = Some(template);
        }
    }

    /// The repo-wide tag family prefix, when the repository has one: an explicit
    /// `tag.tag_prefix`, else `v` for a Cargo lockstep workspace. `None` when
    /// neither holds — nothing states that these crates share a tag.
    fn derived_repo_tag_prefix(&self, base_dir: &std::path::Path) -> Option<String> {
        // The raw `Option`, not `repo_tag_prefix()`: "unset" is the signal that
        // the operator named nothing, and the default only applies once the
        // Cargo manifest says the workspace releases as one unit.
        if let Some(p) = self.tag.as_ref().and_then(|t| t.tag_prefix.as_deref()) {
            return Some(p.to_string());
        }
        workspace_package_version(base_dir).map(|_| Self::DEFAULT_TAG_PREFIX.to_string())
    }

    /// Populate `depends_on` for every crate entry that OMITS it, by reading
    /// the crate's `Cargo.toml` dependency tables (`[dependencies]`,
    /// `[build-dependencies]`, and every `[target.'cfg(...)'.dependencies]`)
    /// and matching against the real on-disk Cargo workspace's member names
    /// ([`discover_cargo_workspace_member_names`]) — the same derivation
    /// `anodizer init` performs at scaffold time
    /// ([`derive_depends_on_from_cargo_toml`]), now re-run at every
    /// config-load so a hand-maintained `crates:` list can never drift stale
    /// behind the crate's real Cargo.toml dependencies.
    /// An explicit `depends_on` (`Some(_)`) is a user override and is never
    /// overwritten.
    ///
    /// Covers every crate the config knows about (top-level `crates:` plus
    /// every `workspaces[].crates[]`), mirroring
    /// [`Self::populate_derived_metadata`]. A single-crate project (no
    /// `crates:` at all) has an empty crate universe, so this is a no-op.
    /// A project with no on-disk Cargo workspace (no root `Cargo.toml`, or
    /// a plain single-package `Cargo.toml`) has only itself as a "member",
    /// so derivation naturally yields no deps.
    pub fn populate_derived_depends_on(&mut self, base_dir: &std::path::Path) {
        let member_names = discover_cargo_workspace_member_names(base_dir);
        if member_names.is_empty() {
            return;
        }

        let derived: HashMap<String, Vec<String>> = self
            .crate_universe()
            .into_iter()
            .filter(|c| c.depends_on.is_none())
            .map(|c| {
                let crate_dir = base_dir.join(&c.path);
                let deps = derive_depends_on_from_cargo_toml(&crate_dir, &member_names);
                (c.name.clone(), deps)
            })
            .collect();

        if derived.is_empty() {
            return;
        }

        for c in self.crates.iter_mut().chain(
            self.workspaces
                .iter_mut()
                .flatten()
                .flat_map(|ws| ws.crates.iter_mut()),
        ) {
            if c.depends_on.is_none()
                && let Some(deps) = derived.get(&c.name)
            {
                c.depends_on = Some(deps.clone());
            }
        }
    }
}

/// Whether a crate named `name` is in a run's `--crate` selection.
///
/// The predicate half of [`Config::selected_crates`], for the few iterations whose
/// source is not the crate universe (an aggregate changelog set, a Cargo member
/// list). An EMPTY selection means every crate.
pub fn crate_is_selected(selected: &[String], name: &str) -> bool {
    selected.is_empty() || selected.iter().any(|s| s == name)
}

/// Whether crates `a` and `b` publish into one GitHub release: both have a
/// `release:` block, name the same repository (case-folded, as GitHub reads
/// it; both unset is the same `origin`) and share a tag family.
fn shares_one_release(a: &CrateConfig, b: &CrateConfig) -> bool {
    let repo = |c: &CrateConfig| {
        c.release.as_ref().map(|r| {
            r.github
                .as_ref()
                .map(|g| (g.owner.to_lowercase(), g.name.to_lowercase()))
        })
    };
    let own = repo(a);
    own.is_some() && own == repo(b) && a.tag_family_template() == b.tag_family_template()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn krate(name: &str) -> CrateConfig {
        CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            ..Default::default()
        }
    }

    /// An empty `--crate` selection is what a single-crate or lockstep run
    /// passes, and it means every crate — a selection that narrowed to nothing
    /// there would publish nothing at all.
    #[test]
    fn an_empty_selection_selects_every_crate() {
        let config = Config {
            crates: vec![krate("core"), krate("cli")],
            ..Default::default()
        };
        let names: Vec<&str> = config
            .selected_crates(&[])
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["core", "cli"]);
    }

    /// A non-empty selection narrows to the named crates, in the universe's own
    /// order, and a name that matches nothing simply selects nothing.
    #[test]
    fn a_named_selection_narrows_to_those_crates() {
        let config = Config {
            crates: vec![krate("core"), krate("cli"), krate("xtask")],
            ..Default::default()
        };
        let selected = vec!["xtask".to_string(), "core".to_string()];
        let names: Vec<&str> = config
            .selected_crates(&selected)
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, ["core", "xtask"]);
        assert!(config.selected_crates(&["nope".to_string()]).is_empty());
    }

    /// A source fragment with every space that does not separate two word
    /// characters removed, so `a . is_empty ( )` and `a.is_empty()` read the
    /// same. The surviving spaces keep `if selected` from reading as one
    /// identifier named `ifselected`.
    fn flatten(text: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let mut out = String::with_capacity(chars.len());
        for (i, &c) in chars.iter().enumerate() {
            if !c.is_whitespace() {
                out.push(c);
                continue;
            }
            let before = chars[..i].iter().rev().find(|c| !c.is_whitespace());
            let after = chars[i + 1..].iter().find(|c| !c.is_whitespace());
            if let (Some(&b), Some(&a)) = (before, after)
                && is_word(b)
                && is_word(a)
            {
                out.push(' ');
            }
        }
        out
    }

    /// The identifier path immediately left of `text`'s end: `selected`,
    /// `selected_crates`, `ctx.options.selected_crates`. Anything that cannot
    /// be part of a path — an operator, a bracket, a space already stripped —
    /// ends it.
    fn identifier_path_before(text: &str) -> &str {
        let start = text
            .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
            .map_or(0, |i| i + 1);
        text[start..].trim_start_matches('.')
    }

    /// Whether a whitespace-stripped source fragment re-types the selection
    /// predicate: an emptiness test on some path, followed by a membership
    /// test on the SAME path, whose subject is a crate `name`. Either
    /// polarity counts.
    ///
    /// Keyed on the shape of the predicate; the local binding's name plays no part. A
    /// check that looked for the name `selected` was blind to the same
    /// predicate written over `selected_crates` or over
    /// `ctx.options.selected_crates`, which is how four sites survived the
    /// sweep it was meant to close. The `.name` subject is what separates
    /// this question from the other emptiness-then-membership pairs in the
    /// tree — a publisher allowlist, a string suffix — which have their own
    /// answers and must not be dragged onto this accessor.
    fn retypes_the_selection_predicate(flat: &str) -> bool {
        for separator in [".is_empty()||", ".is_empty()&&!"] {
            for (idx, _) in flat.match_indices(separator) {
                let path = identifier_path_before(&flat[..idx]);
                if path.is_empty() {
                    continue;
                }
                let rest = &flat[idx + separator.len()..];
                let Some(after) = rest.strip_prefix(path) else {
                    continue;
                };
                let membership =
                    after.starts_with(".contains(") || after.starts_with(".iter().any(");
                if membership && after.contains(".name") {
                    return true;
                }
            }
        }
        false
    }

    /// The four sites that survived the first sweep, spelled as they were
    /// before they were converted. Each must be visible to the shape check,
    /// or the test guards a naming habit and misses the rule.
    #[test]
    fn the_shape_check_sees_the_predicate_under_any_binding_name() {
        for line in [
            "if !selected_crates.is_empty() && !selected_crates.contains(&krate.name) {",
            ".filter(|c| selected_crates.is_empty() || selected_crates.contains(&c.name))",
            "if !ctx.options.selected_crates.is_empty() \
             && !ctx.options.selected_crates.contains(&c.name)",
            "if selected.is_empty() || selected.iter().any(|s| s == &c.name) {",
        ] {
            assert!(
                retypes_the_selection_predicate(&flatten(line)),
                "the shape check cannot see: {line}"
            );
        }
        assert!(
            !retypes_the_selection_predicate(&flatten(
                "if names.is_empty() || other.contains(&c.name) {"
            )),
            "two different paths are not the selection predicate"
        );
    }

    /// "Is this crate in the run's selection" is one question with one answer.
    /// It was re-typed at nearly fifty production sites, in two spellings and
    /// two polarities, so a change to what `--crate` selects had to be made
    /// fifty times. Every iteration now asks [`Config::selected_crates`] or
    /// [`crate_is_selected`]; this test fails the moment a new one does not.
    /// The repository-level artifacts — the source archive, the SBOM
    /// documents, the source RPM, the install scripts, the templated files —
    /// are uploaded by whichever crate's release `release_owner_crate_name`
    /// names, and the verify-release gate expects them there. Every
    /// production function that registers one, and the one derivation that
    /// predicts the SBOM asset names, must read that accessor; one that
    /// registers under `project_name` instead puts the asset on a release
    /// the gate does not look at (or on no release at all).
    #[test]
    fn every_repository_level_registration_uses_the_release_owner() {
        use crate::test_helpers::test_sources::production_corpus;

        const REPOSITORY_LEVEL_KINDS: &[&str] = &[
            "ArtifactKind::SourceArchive",
            "ArtifactKind::Sbom",
            "ArtifactKind::SourceRpm",
            "ArtifactKind::InstallScript",
        ];
        // The templated-files stage registers `UploadableFile`, a kind other
        // stages use for artifacts bound to a crate, so it is named here.
        const NAMED_REGISTRARS: &[&str] = &["stage-templatefiles/src/lib.rs"];
        const DERIVATIONS: &[&str] = &["stage-sbom/src/expected.rs::expected_sbom_assets"];
        const OWNER: &str = "release_owner_crate_name(";
        // Rehydration copies a recorded crate name through; the build stage
        // registers binaries, which are crate-bound by construction.
        const VARIABLE_KIND_OK: &[&str] = &[
            "cli/src/commands/release/split.rs::load_split_contexts_into",
            "stage-build/src/run_helpers.rs::add_artifact",
        ];

        /// A `kind` struct field whose value is not an `ArtifactKind::…`
        /// literal: `kind: kind`, `kind: *kind`, `kind: a.kind`, or the
        /// shorthand `kind,` / `kind }`. Only a field position counts (the
        /// text before it is `{` or `,`), so a `by_kind:` label is not read
        /// as one. Comments are kept in the flattened text, so one spelling
        /// `, kind:` or `{ kind:` is read as a field; that direction fails
        /// the scan loudly and is fixed by rewording the comment.
        fn names_a_variable_kind(flat: &str) -> bool {
            flat.match_indices("kind").any(|(i, _)| {
                let field = i == 0 || matches!(&flat[i - 1..i], "{" | ",");
                if !field {
                    return false;
                }
                let rest = &flat[i + 4..];
                if rest.starts_with(',') || rest.starts_with('}') {
                    return true;
                }
                let Some(value) = rest.strip_prefix(':') else {
                    return false;
                };
                let value = value.split([',', '}']).next().unwrap_or("");
                !value.contains("ArtifactKind::")
            })
        }

        // The owner is the repository's, so it is recorded from the full
        // universe before a workspace overlay narrows `crates`, and the
        // accessor reads that record first; a stage producing one of these
        // artifacts runs only when the owner is in the run.
        const OWNER_RECORD: &str = "cli/src/commands/helpers/workspace.rs::apply_workspace_overlay";
        let mut registrars: Vec<String> = Vec::new();
        let mut registrar_files: Vec<(String, bool)> = Vec::new();
        let mut owner_record_seen = false;
        let mut accessor_seen = false;
        let mut variable_kind_ok_seen: Vec<&str> = Vec::new();
        let mut derivations_seen: Vec<String> = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        for source in production_corpus() {
            let display = source.path.display().to_string().replace('\\', "/");
            for body in &source.bodies {
                let flat: String = body.split_whitespace().collect();
                let name = body
                    .lines()
                    .next()
                    .and_then(|l| l.split("fn ").nth(1))
                    .and_then(|l| l.split(['(', '<']).next())
                    .unwrap_or("?")
                    .to_string();
                let here = format!("{display}::{name}");

                if here.ends_with(OWNER_RECORD) {
                    owner_record_seen = true;
                    let record = flat.find("config.record_repository_crates()");
                    let narrow = flat.find("config.crates=");
                    if !matches!((record, narrow), (Some(r), Some(n)) if r < n) {
                        failures.push(format!(
                            "{here}: must record the repository's crates before it \
                             replaces config.crates"
                        ));
                    }
                }
                if display.ends_with("core/src/config/accessors.rs")
                    && name == "release_owner_crate_name"
                {
                    accessor_seen = true;
                    if !flat.contains("self.repository_universe()") {
                        failures.push(format!(
                            "{here}: must read the repository's universe the overlay \
                             recorded"
                        ));
                    }
                }

                if let Some(derivation) = DERIVATIONS.iter().find(|d| here.ends_with(*d)) {
                    derivations_seen.push((*derivation).to_string());
                    if !flat.contains(OWNER) {
                        failures.push(format!("{here}: the derivation does not ask {OWNER}"));
                    }
                    continue;
                }

                let registers = flat.contains(".artifacts.add(");
                if !registers {
                    continue;
                }
                // A kind passed through a variable cannot be classified, so
                // such a registrar is refused unless it is a rehydration that
                // copies a recorded crate name through.
                if let Some(ok) = VARIABLE_KIND_OK.iter().find(|f| here.ends_with(*f)) {
                    variable_kind_ok_seen.push(ok);
                } else if names_a_variable_kind(&flat) {
                    failures.push(format!(
                        "{here}: registers a kind the scan cannot read; spell the \
                         ArtifactKind literal or name the body in VARIABLE_KIND_OK"
                    ));
                }
                // Any path spelling of the kind ends in the bare one.
                let repository_level = REPOSITORY_LEVEL_KINDS.iter().any(|k| flat.contains(k))
                    || NAMED_REGISTRARS.iter().any(|f| display.ends_with(f));
                if !repository_level {
                    continue;
                }
                registrars.push(here.clone());
                registrar_files.push((
                    display.clone(),
                    calls_the_repository_level_gate(&source.text),
                ));
                if !flat.contains(OWNER) {
                    failures.push(format!("{here}: registers without {OWNER}"));
                }
                if flat.contains("crate_name:ctx.config.project_name")
                    || flat.contains("crate_name:project_name")
                {
                    failures.push(format!("{here}: registers under project_name"));
                }
            }
        }
        for (file, gated) in &registrar_files {
            if !gated {
                failures.push(format!(
                    "{file}: registers a repository-level artifact without a call of \
                     {REPOSITORY_LEVEL_GATE}, so a run that does not release the owner \
                     would still produce it"
                ));
            }
        }
        assert!(owner_record_seen, "{OWNER_RECORD} must still exist");
        assert!(accessor_seen, "release_owner_crate_name must still exist");
        registrars.sort();
        assert!(failures.is_empty(), "{failures:#?}");
        variable_kind_ok_seen.sort();
        assert_eq!(
            variable_kind_ok_seen, VARIABLE_KIND_OK,
            "every VARIABLE_KIND_OK entry must still match a live registrar"
        );
        assert_eq!(
            derivations_seen.len(),
            DERIVATIONS.len(),
            "every named derivation must still exist: {derivations_seen:?}"
        );
        assert_eq!(
            registrars.len(),
            6,
            "the source, sbom (external and built-in), srpm, install-script and \
             templatefiles registrations; a rename that empties the scan must \
             fail here: {registrars:#?}"
        );
    }

    const REPOSITORY_LEVEL_GATE: &str = "skip_repository_level(";

    /// Whether a source calls the repository-level gate in its code: a
    /// mention left in a comment gates nothing.
    fn calls_the_repository_level_gate(source: &str) -> bool {
        crate::test_helpers::test_sources::without_comments(source).contains(REPOSITORY_LEVEL_GATE)
    }

    #[test]
    fn a_repository_level_gate_named_only_in_a_comment_is_not_a_call() {
        let called = "fn run(ctx: &mut Context) {\n    if ctx.skip_repository_level(log, \"x\") { return; }\n}";
        assert!(calls_the_repository_level_gate(called));
        for commented in [
            "fn run(ctx: &mut Context) {\n    // ctx.skip_repository_level(log, \"x\") is not needed\n}",
            "fn run(ctx: &mut Context) {\n    /* skip_repository_level( */\n}",
            "/// Calls `skip_repository_level(` first.\nfn run(ctx: &mut Context) {}",
        ] {
            assert!(!calls_the_repository_level_gate(commented), "{commented}");
        }
    }

    #[test]
    fn the_selection_predicate_is_spelled_once() {
        use crate::test_helpers::test_sources::production_corpus;

        let this_file = std::path::Path::new(file!())
            .file_name()
            .expect("accessors.rs");
        let mut strays: Vec<String> = Vec::new();
        for source in production_corpus() {
            if source.path.file_name() == Some(this_file) {
                continue;
            }
            let lines: Vec<&str> = source.text.lines().collect();
            for (index, line) in lines.iter().enumerate() {
                // rustfmt wraps a long condition, so the emptiness test and
                // the membership test can span consecutive lines; joining
                // the pair reads them as the one expression they are.
                let joined = format!("{line}{}", lines.get(index + 1).unwrap_or(&""));
                if retypes_the_selection_predicate(&flatten(&joined)) {
                    strays.push(format!("{}:{}", source.path.display(), index + 1));
                }
            }
        }
        assert!(
            strays.is_empty(),
            "ask `Config::selected_crates` or `config::crate_is_selected` \
             instead of re-typing the selection predicate: {strays:#?}"
        );
    }
}
