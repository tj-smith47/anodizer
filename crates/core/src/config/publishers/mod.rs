use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::aur_source::AurSourceConfig;
use super::hooks::HookEntry;
use super::string_or_bool::HumanDuration;
use super::{StringOrBool, deserialize_string_or_bool_opt};

mod homebrew;
pub use homebrew::*;

mod chocolatey;
pub use chocolatey::*;

mod winget;
pub use winget::*;

mod aur;
pub use aur::*;

mod krew;
pub use krew::*;

mod nix;
pub use nix::*;

mod schemastore;
pub use schemastore::{SchemaEntry, SchemaMode, SchemastoreConfig};

/// Shared repository configuration used by all git-based publishers
/// (Homebrew, Scoop, Winget, Krew, Nix). A repository reference.
#[derive(Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RepositoryConfig {
    /// Repository owner (GitHub user or organization).
    pub owner: Option<String>,
    /// Repository name.
    pub name: Option<String>,
    /// Auth token for the push to this repository. Supports templates; a
    /// value that renders blank falls through to the publisher's own
    /// variable (`HOMEBREW_TAP_TOKEN`, `SCOOP_BUCKET_TOKEN`,
    /// `KREW_INDEX_TOKEN`, …), then the run's GitHub token (`--token`), then
    /// `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN` and `GH_TOKEN`.
    ///
    /// ```yaml
    /// repository:
    ///   owner: my-org
    ///   name: homebrew-tap
    ///   token: "{{ .Env.TAP_PUSH_TOKEN }}"
    /// ```
    pub token: Option<String>,
    /// Token type: "github" (default), "gitlab", "gitea".
    pub token_type: Option<String>,
    /// Branch to push to (default: repo default branch).
    pub branch: Option<String>,
    /// Git-specific settings for SSH-based publishing.
    pub git: Option<GitRepoConfig>,
    /// Pull request settings for fork-based workflows.
    pub pull_request: Option<PullRequestConfig>,
}

crate::redact::debug_redacted!(RepositoryConfig {
    owner,
    name,
    token_type,
    branch,
    git,
    pull_request,
} redact {
    token,
});

/// Two references name the same repository with the same settings. Owner
/// and name compare without regard to case, as GitHub resolves them, unless
/// either side is a template (`{{`), whose rendered value is unknown here;
/// every other field compares exactly.
impl PartialEq for RepositoryConfig {
    fn eq(&self, other: &Self) -> bool {
        let coordinate = |a: &Option<String>, b: &Option<String>| match (a, b) {
            (Some(a), Some(b)) if !a.contains("{{") && !b.contains("{{") => {
                a.eq_ignore_ascii_case(b)
            }
            _ => a == b,
        };
        coordinate(&self.owner, &other.owner)
            && coordinate(&self.name, &other.name)
            && self.token == other.token
            && self.token_type == other.token_type
            && self.branch == other.branch
            && self.git == other.git
            && self.pull_request == other.pull_request
    }
}

/// Git-specific repository settings for SSH-based publishing.
#[derive(Clone, PartialEq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct GitRepoConfig {
    /// Git URL (e.g. `ssh://git@github.com/owner/repo.git`).
    pub url: Option<String>,
    /// Custom SSH command (e.g. `ssh -i /path/to/key`). Takes precedence
    /// over `private_key` when both are set.
    pub ssh_command: Option<String>,
    /// The SSH private key itself, as its PEM or OpenSSH text.
    /// Supports templates, so a key is usually read from the environment:
    /// `private_key: "{{ .Env.AUR_SSH_KEY }}"`. Written to a temporary
    /// file with mode 0600 for the push.
    pub private_key: Option<String>,
}

crate::redact::debug_redacted!(GitRepoConfig {
    ssh_command,
} redact {
    private_key,
    url,
});

/// Pull request configuration for fork-based publisher workflows.
#[derive(Clone, PartialEq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PullRequestConfig {
    /// Open a pull request. When false, the commit is pushed directly.
    pub enabled: Option<bool>,
    /// Create PR as draft.
    pub draft: Option<bool>,
    /// Body text for the pull request.
    pub body: Option<String>,
    /// Target base repository/branch for the PR.
    pub base: Option<PullRequestBaseConfig>,
    /// Token used to open the pull request. Supports templates. Unset, or
    /// set to a value that renders blank, it falls through to
    /// `repository.token`, then the publisher's own variables
    /// (`HOMEBREW_TAP_TOKEN`, `SCOOP_BUCKET_TOKEN`, `KREW_INDEX_TOKEN`,
    /// `HOMEBREW_CORE_GITHUB_TOKEN` then `COMMITTER_TOKEN`, …), then the
    /// run's GitHub token (`--token`) on a GitHub run, then
    /// `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN` and `GH_TOKEN`. Every publisher
    /// that opens a pull request reads this one order. Set it when the token that pushes
    /// to the fork may not open pull requests against the upstream
    /// repository (a fine-grained token scoped to the fork beside a classic
    /// token for `microsoft/winget-pkgs`, for example).
    ///
    /// ```yaml
    /// repository:
    ///   token: "{{ .Env.FORK_TOKEN }}"
    ///   pull_request:
    ///     enabled: true
    ///     token: "{{ .Env.UPSTREAM_PR_TOKEN }}"
    /// ```
    pub token: Option<String>,
}

crate::redact::debug_redacted!(PullRequestConfig {
    enabled,
    draft,
    body,
    base,
} redact {
    token,
});

/// Target base for pull requests (upstream repo to PR against).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PullRequestBaseConfig {
    /// Owner of the upstream repository to PR against.
    pub owner: Option<String>,
    /// Name of the upstream repository to PR against.
    pub name: Option<String>,
    /// Base branch of the upstream repository to target with the PR.
    pub branch: Option<String>,
}

/// Shared commit author configuration with optional GPG/SSH signing.
/// Commit-author identity for publisher commits.
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CommitAuthorConfig {
    /// Git commit author display name.
    pub name: Option<String>,
    /// Git commit author email address.
    pub email: Option<String>,
    /// Commit signing configuration.
    pub signing: Option<CommitSigningConfig>,
    /// When true, omit the explicit `-c user.name=` / `-c user.email=`
    /// overrides at commit time and let the running git client use the
    /// invoking GitHub App's identity (i.e. the `<app-slug>[bot]@users.noreply.github.com`
    /// account that the GitHub Actions checkout step has already configured
    /// in the repo's local git config).
    ///
    /// The use-github-app-token toggle
    /// uses the local git identity; the canonical use-case is
    /// PRs against `homebrew/homebrew-core` / `kubernetes-sigs/krew-index`
    /// / `microsoft/winget-pkgs` opened from a GitHub App workflow, where
    /// EasyCLA / DCO / signed-commit policies require the App's identity
    /// to complete the merge; a per-user bot identity is refused.
    #[serde(default)]
    pub use_github_app_token: bool,
}

impl CommitAuthorConfig {
    /// Fill in the anodizer default name/email when either field is empty.
    /// The commit-author defaulting, which
    /// runs during the Default pass — so validation messages that reference
    /// commit-author identity see non-empty strings.
    pub fn normalize_defaults(&mut self) {
        if self.name.as_deref().is_none_or(str::is_empty) {
            self.name = Some("anodizer".to_string());
        }
        if self.email.as_deref().is_none_or(str::is_empty) {
            self.email = Some("bot@anodizer.dev".to_string());
        }
    }
}

/// Commit signing configuration (GPG, x509, or SSH).
#[derive(Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CommitSigningConfig {
    /// Enable commit signing.
    pub enabled: Option<bool>,
    /// Signing key identifier.
    pub key: Option<String>,
    /// Signing program (e.g. `gpg`, `gpg2`).
    pub program: Option<String>,
    /// Signing format: "openpgp" (default), "x509", or "ssh".
    pub format: Option<String>,
}

crate::redact::debug_redacted!(CommitSigningConfig {
    enabled,
    program,
    format,
} redact {
    key,
});

#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PublishConfig {
    /// Publish to crates.io. Presence opts in; use `cargo: { skip: true }` to opt out.
    pub cargo: Option<CargoPublishConfig>,
    /// Homebrew formula publishing configuration.
    pub homebrew: Option<HomebrewConfig>,
    /// Homebrew Cask for this crate (macOS `.app` bundles and binaries),
    /// with the same fields as a top-level `homebrew_casks:` entry. Beside a
    /// `homebrew:` formula block the cask goes into the formula's tap in the
    /// same commit, unless its own `repository:` names a different tap;
    /// without one it is pushed to its own `repository:`. `homebrew.cask:` is
    /// the same setting; set one of the two.
    pub homebrew_cask: Option<HomebrewCaskConfig>,
    /// Scoop manifest publishing configuration.
    pub scoop: Option<ScoopConfig>,
    /// Chocolatey package publishing configuration.
    pub chocolatey: Option<ChocolateyConfig>,
    /// WinGet manifest publishing configuration.
    pub winget: Option<WingetConfig>,
    /// AUR (Arch User Repository) binary package publishing configuration.
    pub aur: Option<AurConfig>,
    /// AUR source package publishing configuration (source-only PKGBUILD; no -bin package).
    pub aur_source: Option<AurSourceConfig>,
    /// Krew (kubectl plugin manager) manifest publishing configuration.
    pub krew: Option<KrewConfig>,
    /// Nix derivation publishing configuration.
    pub nix: Option<NixConfig>,

    /// Hooks that fire once per FAILED publisher. Each entry is a standard
    /// hook (`cmd` / `dir` / `env` / `output`), and its templates can also
    /// read `{{ .Publisher }}`,
    /// `{{ .Error }}`, `{{ .Version }}`, `{{ .Tag }}`, `{{ .Group }}`
    /// (Assets/Manager/Submitter), `{{ .Required }}`,
    /// `{{ .RolledBack }}` — always `false` during a release, which never
    /// withdraws anything on its own; withdrawal is `anodizer tag rollback`
    /// — and
    /// `{{ .RunReport }}`, the path of this run's already-written
    /// `./dist/run-<id>/report.json` (per-publisher outcomes including
    /// rollback results; empty in snapshot/dry-run or when the report
    /// could not be persisted). The same values
    /// are also exported to the hook process as environment variables:
    /// `ANODIZER_PUBLISHER`, `ANODIZER_ERROR`, `ANODIZER_VERSION`,
    /// `ANODIZER_TAG`, `ANODIZER_GROUP`, `ANODIZER_REQUIRED`,
    /// `ANODIZER_ROLLED_BACK`, `ANODIZER_RUN_REPORT`. A hook's own
    /// failure is logged as a warning and never changes the release outcome.
    ///
    /// Security: the rendered `cmd` string is parsed by the host's shell
    /// (`sh -c`, or `cmd.exe` on a Windows host without `sh`), and
    /// `{{ .Error }}` carries untrusted remote text (HTTP error bodies, git
    /// stderr) — interpolating it into `cmd` lets crafted error content
    /// break quoting and execute. Read untrusted values from the env vars
    /// instead (`$ANODIZER_ERROR`), and pass `anodizer notify --raw` so the
    /// text is sent literally with no Tera rendering. The outbound
    /// notification body is secret-redacted by default, so a secret reference
    /// smuggled into the error body is masked (sent as `$NAME`) even without
    /// `--raw`; `--raw` stays recommended because it avoids re-rendering
    /// already-final text and keeps untrusted content out of the shell-parsed
    /// `cmd` string:
    ///
    /// ```yaml
    /// publish:
    ///   on_error:
    ///     - cmd: 'anodizer notify --raw "anodizer: $ANODIZER_PUBLISHER failed @ $ANODIZER_VERSION: $ANODIZER_ERROR"'
    /// ```
    ///
    /// On a Windows host without `sh` the hook runs through `cmd.exe`,
    /// which leaves `$ANODIZER_ERROR` as written and expands
    /// `%ANODIZER_ERROR%` before it parses the line, so `%ANODIZER_ERROR%`
    /// is as unsafe as `{{ .Error }}`. Read the variable inside PowerShell,
    /// escaping its quotes and backslashes so it reaches `anodizer` as one
    /// argument after `--`:
    ///
    /// ```yaml
    /// publish:
    ///   on_error:
    ///     - cmd: >-
    ///         powershell -NoProfile -Command "anodizer notify --raw -- ('failed: ' + ($env:ANODIZER_ERROR -replace ('(\\*)' + [char]34), ('$1$1\' + [char]34) -replace '(\\+)$', '$1$1'))"
    /// ```
    pub on_error: Option<Vec<HookEntry>>,

    /// Hooks that fire once per publisher `anodizer tag rollback` REVERTED —
    /// including a publisher that itself `Succeeded` and is being withdrawn
    /// because the whole release is (the case `on_error`, which fires solely
    /// for a failed publisher, does not cover). A publisher whose
    /// rollback was attempted but could not complete fires this too, with
    /// `{{ .RollbackFailed }}` set to `true` so the hook can escalate the
    /// orphaned-artifact case, and so does one whose work no rollback can
    /// remove (a version a registry never deletes, a merged pull request),
    /// with `{{ .RollbackStatus }}` set to `left-in-place-by-design`. Each entry is a standard hook (`cmd` / `dir` /
    /// `env` / `output`); the template variables add `{{ .Publisher }}`,
    /// `{{ .Version }}`, `{{ .Tag }}`, `{{ .Group }}`
    /// (Assets/Manager/Submitter), `{{ .Required }}`, `{{ .RollbackFailed }}`
    /// (`true` when the revert itself failed or could not be attempted),
    /// `{{ .RollbackStatus }}` (`rolled-back`, `rollback-failed` or
    /// `left-in-place-by-design`), `{{ .Error }}` (the rollback failure
    /// message or the targets left in place by design, empty on a clean
    /// revert), and `{{ .Reason }}` (the
    /// trigger cause, distinct from `{{ .Error }}` — empty here, because the
    /// unwind replays state a prior process persisted). The same values are
    /// exported to the hook process as `ANODIZER_PUBLISHER`, `ANODIZER_VERSION`,
    /// `ANODIZER_TAG`, `ANODIZER_GROUP`, `ANODIZER_REQUIRED`,
    /// `ANODIZER_ROLLBACK_FAILED`, `ANODIZER_ROLLBACK_STATUS`, `ANODIZER_ERROR`, and
    /// `ANODIZER_ROLLBACK_REASON`. A hook's own failure is
    /// logged as a warning and never changes the release outcome or aborts the
    /// remaining rollbacks. It is independent of `on_error`: a publisher that
    /// both failed and was rolled back fires both. On a Windows host without
    /// `sh` the hook runs through `cmd.exe`, where `$NAME` is not expanded
    /// and `%ANODIZER_ERROR%` is parsed as part of the command; read the
    /// variables inside PowerShell the way the `on_error` example does.
    ///
    /// ```yaml
    /// publish:
    ///   on_rollback:
    ///     - cmd: 'anodizer notify --raw "anodizer: $ANODIZER_PUBLISHER reverted @ $ANODIZER_VERSION (rollback_failed=$ANODIZER_ROLLBACK_FAILED)"'
    /// ```
    pub on_rollback: Option<Vec<HookEntry>>,
}

/// `cargo publish` flags.
///
/// Presence under `publish:` opts the crate in; use `skip: true` (or a
/// template rendering `true` or `1`) to opt out. There is no `enabled` field — presence is
/// the on-switch.
///
/// Fields intentionally omitted because anodizer owns them:
/// - `--package` / `--workspace` / `--exclude`: the top-level `crates[]`
///   axis owns crate selection.
/// - `--dry-run`: pipeline-level CLI ergonomics (`anodizer release --dry-run`).
/// - `-v` / `-q` / `--color`: CLI ergonomics with no config key.
/// - `--config` / `-Z`: cargo CLI escape hatches; out of scope.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CargoPublishConfig {
    /// Alternate registry name from `~/.cargo/config.toml` (`--registry`).
    pub registry: Option<String>,
    /// Registry index URL (`--index`).
    pub index: Option<String>,
    /// Seconds to wait for the crates.io sparse index to publish a crate
    /// before its dependents are pushed (anodizer-original — no `cargo
    /// publish` equivalent).
    pub index_timeout: Option<u64>,
    /// Pre-publish gate that polls crates.io for every workspace-internal
    /// dep of the crate being published, blocking until each is queryable
    /// at its expected version. Required for multi-tag-multi-crate
    /// workspaces (e.g. cfgd) where per-crate tags fire independent
    /// `Release.yml` runs that would otherwise race the sparse-index
    /// propagation.
    ///
    /// Single-crate workspaces and lockstep-bumped monorepos (anodizer
    /// itself) leave this off — there is no inter-tag race to gate on.
    pub wait_for_workspace_deps: Option<WaitForWorkspaceDepsConfig>,

    /// Skip the local `cargo build --release` verification step (`--no-verify`).
    pub no_verify: Option<bool>,
    /// Allow publishing with an uncommitted working tree (`--allow-dirty`).
    pub allow_dirty: Option<bool>,

    /// Crate features to activate (`--features`).
    pub features: Option<Vec<String>>,
    /// Activate every feature, including `default` (`--all-features`).
    pub all_features: Option<bool>,
    /// Disable the `default` feature set (`--no-default-features`).
    pub no_default_features: Option<bool>,

    /// Build target triple for the verification step (`--target`).
    pub target: Option<String>,
    /// Override the cargo target directory (`--target-dir`).
    pub target_dir: Option<PathBuf>,
    /// Number of parallel compile jobs for verification (`--jobs`).
    pub jobs: Option<u32>,
    /// Continue on errors when verifying multiple crates (`--keep-going`).
    pub keep_going: Option<bool>,

    /// Path to the crate's `Cargo.toml` (`--manifest-path`).
    pub manifest_path: Option<PathBuf>,
    /// Require an up-to-date `Cargo.lock` matching the resolver (`--locked`).
    pub locked: Option<bool>,
    /// Require offline resolution with no network access (`--offline`).
    pub offline: Option<bool>,
    /// Both `--locked` and `--offline` (`--frozen`).
    pub frozen: Option<bool>,

    /// Whether the publish authenticates with a long-lived API token
    /// (`CARGO_REGISTRY_TOKEN`) or with GitHub Actions OIDC (crates.io
    /// Trusted Publishing). Default `auto`: a token when one is present,
    /// otherwise a Trusted-Publishing exchange when an OIDC context is
    /// available.
    ///
    /// `oidc` creates a short-lived crates.io token from a GitHub Actions
    /// id-token — no stored `CARGO_REGISTRY_TOKEN` is needed — and revokes it
    /// after the publish loop. The token is workspace-scoped: one token
    /// authorizes every crate whose Trusted-Publisher config matches this
    /// repository/workflow, so a lockstep workspace creates one token and reuses it
    /// for all crates.
    ///
    /// When omitted, `auto` applies. A `defaults.publish.cargo.auth` value is
    /// inherited by every crate's `publish.cargo` block that omits `auth`.
    // Optional so the defaults merge, which fills only missing keys, can
    // fill it: a bare enum always serializes a concrete value, so an `oidc`
    // default would silently become `auto`. Read through `resolved_auth`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<CargoAuthMode>,

    /// Skip this publisher; supports template strings or bool.
    /// Truthy renders disable the publisher without removing the block.
    #[serde(default, deserialize_with = "deserialize_string_or_bool_opt")]
    pub skip: Option<StringOrBool>,
    /// Override whether this publisher failing should fail the overall release.
    ///
    /// Default: `true` — a failure here aborts the release.
    /// Set to `false` to log failures but continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    /// Template-conditional gate: when the rendered result is falsy
    /// (`"false"` / `"0"` / `"no"` / empty), the cargo publisher is
    /// skipped. Render failure hard-errors. Config key: the publisher's `if:`.
    /// An absent, empty or blank `if:` imposes no gate and always runs; the
    /// falsy test applies to what a non-blank gate renders.
    #[serde(rename = "if")]
    pub if_condition: Option<String>,
    /// When `true`, a triggered rollback leaves this publisher's work in
    /// place and does not try to undo it. Default `false`.
    pub retain_on_rollback: Option<bool>,
}

impl PublishConfig {
    /// The crate's Homebrew Cask: `publish.homebrew_cask:`, else the
    /// `cask:` sub-block of `publish.homebrew:`. The two spellings configure
    /// the same cask, and every reader asks this accessor so they publish
    /// identically. A loaded config carries at most one of them: the loader
    /// rejects a block that sets both and moves the sub-block into
    /// `homebrew_cask`, so defaults merge into one field.
    pub fn homebrew_cask(&self) -> Option<&HomebrewCaskConfig> {
        self.homebrew_cask
            .as_ref()
            .or_else(|| self.homebrew.as_ref()?.cask.as_ref())
    }
}

impl CargoPublishConfig {
    /// The effective authentication mode: the configured [`CargoAuthMode`] or
    /// [`CargoAuthMode::Auto`] when `auth` was omitted. The single collapse
    /// point every read site shares so a missing `auth` resolves identically
    /// in credential resolution and preflight requirements.
    pub fn resolved_auth(&self) -> CargoAuthMode {
        self.auth.unwrap_or_default()
    }
}

/// How a `publish.cargo` block authenticates its `cargo publish`: a
/// long-lived crates.io API token, or GitHub Actions OIDC (crates.io Trusted
/// Publishing, which creates a short-lived token per run — no stored secret).
///
/// crates.io publishes through the `cargo` CLI, but the Trusted-Publishing
/// exchange (Actions id-token → crates.io publish token) is performed by
/// anodizer itself: it creates one token before the dependency-order publish
/// loop, supplies it to every `cargo publish` via `CARGO_REGISTRY_TOKEN`, and
/// revokes it (best-effort) after the loop. The issued token is
/// workspace-scoped, so a single token authorizes every crate whose
/// Trusted-Publisher config matches this repository/workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CargoAuthMode {
    /// Use a token when one is available (`CARGO_REGISTRY_TOKEN`); otherwise,
    /// when an OIDC context is present, create a Trusted-Publishing token.
    /// Errors only when neither is available.
    #[default]
    Auto,
    /// Authenticate only with the token, with no OIDC attempt. Errors if
    /// `CARGO_REGISTRY_TOKEN` is unset. This is anodizer's historical
    /// behaviour.
    Token,
    /// Authenticate only with OIDC (Trusted Publishing), with no token
    /// fallback. Errors if the GitHub Actions OIDC request env
    /// (`ACTIONS_ID_TOKEN_REQUEST_URL` / `_TOKEN`) is absent, so a
    /// misconfigured Trusted Publisher fails the release loudly.
    Oidc,
}

/// Pre-publish polling gate for `cargo publish`. When `enabled`, the cargo
/// publisher reads its crate's manifest, identifies every dep that points
/// at another crate in the same anodizer workspace, and polls
/// `https://index.crates.io/<prefix>/<name>` until each `(name, version)`
/// pair is queryable. Only then does `cargo publish` run.
///
/// Default: disabled. Anodizer's own workspaces publish lockstep with one
/// tag; this feature only kicks in for multi-tag-multi-crate workspaces
/// like cfgd where downstream crates can otherwise race the sparse-index
/// propagation of their upstream deps.
///
/// Complementary to `cargo.index_timeout`: this gate runs BEFORE publish
/// (waits for *upstream* deps to arrive), while `index_timeout` runs AFTER
/// publish (waits for the *just-published* crate to arrive before the next
/// dependent in the same run starts).
///
/// ```yaml
/// crates:
///   - name: myapp
///     path: .
///     publish:
///       cargo:
///         wait_for_workspace_deps:
///           enabled: true
///           poll_interval: 5s
///           max_wait: 5m
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WaitForWorkspaceDepsConfig {
    /// Master switch. Default `false` preserves today's behavior for
    /// single-crate workspaces and lockstep monorepos.
    pub enabled: Option<bool>,
    /// Time between successive index probes. Humantime-style string
    /// (e.g. `"5s"`, `"500ms"`, `"1m"`). Default: `"5s"`.
    pub poll_interval: Option<HumanDuration>,
    /// Hard ceiling on the total wait. The publisher bails with a clear
    /// error once `max_wait` elapses without every dep appearing.
    /// Humantime-style string (e.g. `"5m"`, `"30s"`). Default: `"5m"`.
    pub max_wait: Option<HumanDuration>,
}

impl WaitForWorkspaceDepsConfig {
    /// Default poll interval — short enough to feel snappy when the
    /// upstream's publish arrives quickly, long enough that a 5-minute
    /// wait window costs at most 60 HTTP probes.
    pub const DEFAULT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

    /// Default ceiling — five minutes matches the historical
    /// `index_timeout` default and covers the worst-case sparse-index
    /// CDN propagation window observed in practice.
    pub const DEFAULT_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

    /// Resolve `enabled`, defaulting to `false` (master switch off).
    pub fn resolved_enabled(&self) -> bool {
        self.enabled.unwrap_or(false)
    }

    /// Resolve `poll_interval`, falling back to
    /// [`Self::DEFAULT_POLL_INTERVAL`].
    pub fn resolved_poll_interval(&self) -> std::time::Duration {
        self.poll_interval
            .map(|d| d.duration())
            .unwrap_or(Self::DEFAULT_POLL_INTERVAL)
    }

    /// Resolve `max_wait`, falling back to [`Self::DEFAULT_MAX_WAIT`].
    pub fn resolved_max_wait(&self) -> std::time::Duration {
        self.max_wait
            .map(|d| d.duration())
            .unwrap_or(Self::DEFAULT_MAX_WAIT)
    }
}

/// Uniform access to the `required` / `retain_on_rollback` release-gate
/// overrides that every publisher config block carries.
///
/// The publish registry collapses these overrides across all of a
/// publisher's config sources (per-crate blocks over the full crate
/// universe, top-level entry lists) into a single publisher-level value.
/// Implementing this trait, with no hand-copied field accessor chain per
/// publisher, makes it impossible for a publisher to collapse
/// `required` but forget the parallel `retain_on_rollback` collapse (or
/// vice versa).
pub trait PublisherGateOverrides {
    /// Config-level `required:` override. `None` keeps the publisher's
    /// built-in default; `Some(true)` anywhere escalates the release gate.
    fn required_override(&self) -> Option<bool>;
    /// Config-level `retain_on_rollback:` override. `Some(true)` anywhere
    /// opts the publisher's successful work out of rollback.
    fn retain_on_rollback_override(&self) -> Option<bool>;
}

macro_rules! impl_publisher_gate_overrides {
    ($($t:ty),+ $(,)?) => {
        $(impl PublisherGateOverrides for $t {
            fn required_override(&self) -> Option<bool> {
                self.required
            }
            fn retain_on_rollback_override(&self) -> Option<bool> {
                self.retain_on_rollback
            }
        })+
    };
}

impl_publisher_gate_overrides!(
    CargoPublishConfig,
    HomebrewConfig,
    HomebrewCaskConfig,
    ScoopConfig,
    ChocolateyConfig,
    WingetConfig,
    AurConfig,
    AurSourceConfig,
    KrewConfig,
    NixConfig,
    super::ReleaseConfig,
    super::DockerHubConfig,
    super::ArtifactoryConfig,
    super::UploadConfig,
    super::CloudSmithConfig,
    super::NpmConfig,
    super::GemFuryConfig,
    super::PypiConfig,
    super::HomebrewCoreConfig,
    super::IruConfig,
);

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn normalize_defaults_fills_missing_name_and_email() {
        let mut c = CommitAuthorConfig::default();
        c.normalize_defaults();
        assert_eq!(c.name.as_deref(), Some("anodizer"));
        assert_eq!(c.email.as_deref(), Some("bot@anodizer.dev"));
    }

    #[test]
    fn normalize_defaults_treats_empty_string_as_missing() {
        let mut c = CommitAuthorConfig {
            name: Some(String::new()),
            email: Some(String::new()),
            ..Default::default()
        };
        c.normalize_defaults();
        assert_eq!(c.name.as_deref(), Some("anodizer"));
        assert_eq!(c.email.as_deref(), Some("bot@anodizer.dev"));
    }

    #[test]
    fn normalize_defaults_preserves_user_supplied_identity() {
        let mut c = CommitAuthorConfig {
            name: Some("Release Bot".into()),
            email: Some("release@corp.example".into()),
            ..Default::default()
        };
        c.normalize_defaults();
        assert_eq!(c.name.as_deref(), Some("Release Bot"));
        assert_eq!(c.email.as_deref(), Some("release@corp.example"));
    }

    #[test]
    fn cargo_auth_mode_defaults_to_auto() {
        assert_eq!(CargoAuthMode::default(), CargoAuthMode::Auto);
        // An omitted `auth` collapses to Auto through the accessor.
        assert_eq!(
            CargoPublishConfig::default().resolved_auth(),
            CargoAuthMode::Auto
        );
    }

    #[test]
    fn cargo_auth_mode_deserializes_kebab_case() {
        assert_eq!(
            serde_yaml_ng::from_str::<CargoAuthMode>("auto").unwrap(),
            CargoAuthMode::Auto
        );
        assert_eq!(
            serde_yaml_ng::from_str::<CargoAuthMode>("token").unwrap(),
            CargoAuthMode::Token
        );
        assert_eq!(
            serde_yaml_ng::from_str::<CargoAuthMode>("oidc").unwrap(),
            CargoAuthMode::Oidc
        );
        assert!(serde_yaml_ng::from_str::<CargoAuthMode>("bogus").is_err());
    }

    #[test]
    fn resolved_auth_returns_explicit_value() {
        let cfg = CargoPublishConfig {
            auth: Some(CargoAuthMode::Oidc),
            ..Default::default()
        };
        assert_eq!(cfg.resolved_auth(), CargoAuthMode::Oidc);
    }

    #[test]
    fn wait_for_workspace_deps_defaults() {
        let d = WaitForWorkspaceDepsConfig::default();
        assert!(!d.resolved_enabled());
        assert_eq!(d.resolved_poll_interval(), Duration::from_secs(5));
        assert_eq!(d.resolved_max_wait(), Duration::from_secs(300));
    }

    #[test]
    fn wait_for_workspace_deps_user_values_win() {
        let cfg: WaitForWorkspaceDepsConfig =
            serde_yaml_ng::from_str("enabled: true\npoll_interval: 10s\nmax_wait: 2m").unwrap();
        assert!(cfg.resolved_enabled());
        assert_eq!(cfg.resolved_poll_interval(), Duration::from_secs(10));
        assert_eq!(cfg.resolved_max_wait(), Duration::from_secs(120));
    }

    #[test]
    fn gate_overrides_expose_required_and_retain() {
        let cfg = CargoPublishConfig {
            required: Some(false),
            retain_on_rollback: Some(true),
            ..Default::default()
        };
        assert_eq!(cfg.required_override(), Some(false));
        assert_eq!(cfg.retain_on_rollback_override(), Some(true));
        // Defaults leave both as None (keep the publisher's built-in gate).
        let bare = CargoPublishConfig::default();
        assert_eq!(bare.required_override(), None);
        assert_eq!(bare.retain_on_rollback_override(), None);
    }
}
