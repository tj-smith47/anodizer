//! Per-publisher run evidence (the `evidence.json` shape).
//!
//! [`PublishEvidence`] captures what a publisher actually pushed plus
//! the operator-public coordinates a later `anodizer tag rollback`
//! consumes. The [`extra`] slot used to be a free-form
//! `serde_json::Value`; it is now a typed enum
//! ([`PublishEvidenceExtra`]) so the type system structurally
//! prevents credential leakage — a publisher cannot serialize a
//! credential-shaped field into evidence because the variant struct
//! has no such field to hold it.
//!
//! Wire format is preserved: `#[serde(untagged)]` on the enum keeps
//! the rendered JSON identical to the prior free-form
//! `{ "<publisher>_targets": [...] }` shape, so consumers of
//! `./dist/run-<id>/report.json` and `summary.json` see the same bytes.
//!
//! [`extra`]: PublishEvidence::extra

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

mod artifactory;
mod blob;
mod draft_listing;
mod iru;
mod mcp;
mod npm;
mod pypi;
pub use artifactory::*;
pub use blob::*;
pub use draft_listing::{CredentialFingerprint, DraftListing, DraftListingRecords};
pub use iru::*;
use mcp::carries_secret_by_default;
pub use mcp::*;
pub use npm::*;
pub use pypi::*;

/// One entry in [`HomebrewExtra::homebrew_targets`] — the operator-public
/// snapshot of a single tap push. Mirrors the serialized field set of
/// `HomebrewTarget` in `stage-publish/src/homebrew/publisher.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HomebrewTargetSnapshot {
    /// Per-target label — formula name, cask name, or `homebrew_casks`
    /// for the top-level path.
    pub target: String,
    /// HTTPS clone URL of the tap repo.
    pub repo_url: String,
    /// Branch the publish path pushed to. `None` means default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Env var NAME to consult for the rollback re-clone token.
    /// NEVER the token VALUE.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env_var: Option<String>,
    /// Full sha of the commit this run pushed to the repository. A rollback
    /// reverts exactly this commit; a record without one (written before the
    /// field existed) is skipped with a warning, because the branch head may
    /// by then be someone else's commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// URL of the pull request opened for this push, when one was opened and
    /// the transport reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HomebrewExtra {
    pub homebrew_targets: Vec<HomebrewTargetSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ScoopTargetSnapshot {
    pub target: String,
    pub repo_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env_var: Option<String>,
    /// Full sha of the commit this run pushed to the repository. A rollback
    /// reverts exactly this commit; a record without one (written before the
    /// field existed) is skipped with a warning, because the branch head may
    /// by then be someone else's commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// URL of the pull request opened for this push, when one was opened and
    /// the transport reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ScoopExtra {
    pub scoop_targets: Vec<ScoopTargetSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct NixTargetSnapshot {
    pub target: String,
    pub repo_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env_var: Option<String>,
    /// Full sha of the commit this run pushed to the repository. A rollback
    /// reverts exactly this commit; a record without one (written before the
    /// field existed) is skipped with a warning, because the branch head may
    /// by then be someone else's commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// URL of the pull request opened for this push, when one was opened and
    /// the transport reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct NixExtra {
    pub nix_targets: Vec<NixTargetSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct WingetTargetSnapshot {
    pub target: String,
    pub crate_name: String,
    pub package_id: String,
    pub version: String,
    pub upstream_owner: String,
    pub upstream_repo: String,
    pub fork_owner: String,
    pub branch: String,
    /// URL of the pull request opened for this push, when one was opened and
    /// the transport reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct WingetExtra {
    pub winget_targets: Vec<WingetTargetSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ChocolateyTargetSnapshot {
    pub target: String,
    pub crate_name: String,
    pub package_id: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ChocolateyExtra {
    pub chocolatey_targets: Vec<ChocolateyTargetSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct KrewTargetSnapshot {
    pub target: String,
    pub upstream_owner: String,
    pub upstream_repo: String,
    pub fork_owner: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env_var: Option<String>,
    /// URL of the pull request opened for this push, when one was opened and
    /// the transport reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
}

// NOTE: no `deny_unknown_fields` here (every sibling extra struct has it).
// An intra-branch iteration carried a `bot_template_pre_image_shas` field
// that was removed before any release tag. Tolerating unknown keys lets a
// `report.json` written by such a build still deserialize for rollback;
// the orphan key is simply ignored. Adding it back would resurrect a field
// that never shipped, so the lenient decode is the durable fix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct KrewExtra {
    /// One entry per crate whose krew publish opened a PR against the
    /// upstream krew-index (the `PrDirect` initial-submission flow).
    /// Empty for plugins already in krew-index, which take the
    /// self-contained webhook path: the krew-release-bot server owns
    /// the krew-index PR there, so anodizer has no PR to roll back.
    pub krew_targets: Vec<KrewTargetSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AurTargetSnapshot {
    pub target: String,
    /// AUR SSH URL — operator-public coordinate.
    pub git_url: String,
    /// Full sha of the commit this run pushed to the repository. A rollback
    /// reverts exactly this commit; a record without one (written before the
    /// field existed) is skipped with a warning, because the branch head may
    /// by then be someone else's commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AurExtra {
    pub aur_our_targets: Vec<AurTargetSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AurSourceTargetSnapshot {
    pub target: String,
    pub package: String,
    pub tag: String,
    pub git_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AurSourceExtra {
    pub aur_source_targets: Vec<AurSourceTargetSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DockerhubTargetSnapshot {
    pub target: String,
    pub repo_url: String,
    pub namespace: String,
    pub name: String,
    /// DockerHub login — operator-public.
    pub username: String,
    /// Env var NAME the rollback path consults to re-resolve the password.
    /// NEVER the password VALUE.
    pub secret_env_var: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_full_description: Option<String>,
    /// The repository's `is_private`, read by the release's GET before its
    /// PATCH. Docker Hub answers 404 for a private repository a token cannot
    /// see, so a rollback reads a 404 as a deleted repository only when this
    /// says the repository was public. `None` in a record written before
    /// anodizer kept it, which proves nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_private: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DockerhubExtra {
    pub dockerhub_targets: Vec<DockerhubTargetSnapshot>,
}

/// One crate whose `cargo publish` SUCCEEDED during this run, recorded
/// at the moment of success so rollback can yank exactly what went live.
///
/// `version` is the per-crate version actually published (workspaces with
/// mixed cadences publish different versions per crate). `registry` /
/// `index` mirror the `publish.cargo.registry` / `publish.cargo.index`
/// the publish used so the yank targets the SAME registry — both are
/// operator-public identifiers (a registry name, an index URL), never
/// credential bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CargoYankTargetSnapshot {
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CargoExtra {
    pub cargo_yank_targets: Vec<CargoYankTargetSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CloudsmithTargetSnapshot {
    pub org: String,
    pub repo: String,
    pub filename: String,
    #[serde(default)]
    pub slug: Option<String>,
    /// The slug of the Cloudsmith user the upload's API key authenticated
    /// as (`GET /user/self/`). A rollback reads a 404 on the package's
    /// DELETE as absent only when its own key is that user's. `None` when
    /// the run could not read it, or the record predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploader: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CloudsmithExtra {
    pub cloudsmith_targets: Vec<CloudsmithTargetSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SnapcraftTargetSnapshot {
    pub crate_name: String,
    pub package_name: String,
    #[serde(default)]
    pub channel: Option<String>,
    /// The snapcraft architecture this entry's revision was issued for
    /// (`amd64`, `arm64`, …). A dual-arch snap creates one Snap Store revision
    /// per architecture, so the evidence carries one entry per arch and a
    /// `promote --from-run` releases every arch's recorded revision. `None`
    /// on a planned-but-unprocessed snapshot or an older report predating the
    /// per-arch model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    /// The version this run uploaded, so post-publish verification can probe
    /// the store's channel map for it.
    #[serde(default)]
    pub version: Option<String>,
    /// The Snap Store answered the upload with a manual-review hold: the
    /// binary was accepted but is NOT live in any channel until a human
    /// approves it. Recorded so the verify-release landing check and
    /// `anodizer tag rollback` consumers see the unresolved state
    /// instead of a silent "uploaded".
    #[serde(default)]
    pub held_for_review: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SnapcraftExtra {
    pub snapcraft_targets: Vec<SnapcraftTargetSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GithubReleaseTargetSnapshot {
    pub crate_name: String,
    pub owner: String,
    pub repo: String,
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<u64>,
    /// Whether the releases listing (`GET /repos/{owner}/{repo}/releases`),
    /// read with the token that created the release while it was still a
    /// draft, held that draft. A fine-grained or GitHub App user token proves
    /// a release absent at rollback only with `Some(true)` read by the same
    /// token ([`drafts_listed_by`](Self::drafts_listed_by)); `None` when the
    /// run did not ask (the release was already live, or the listing failed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drafts_listed: Option<bool>,
    /// The token that read [`drafts_listed`](Self::drafts_listed), as a
    /// fingerprint; `None` on a record written before it was kept, which
    /// proves nothing at rollback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drafts_listed_by: Option<CredentialFingerprint>,
    /// The forge the release is on when it is not GitHub: a GitLab or Gitea
    /// release, which `anodizer tag rollback` deletes through that forge's
    /// API. `None` on a GitHub release and on a record written before the
    /// field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge: Option<crate::scm::ScmTokenType>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GithubReleaseExtra {
    pub github_release_targets: Vec<GithubReleaseTargetSnapshot>,
}

/// Operator-public snapshot of a single GemFury push of one artifact file.
/// Stored in [`GemFuryExtra::gemfury_targets`] so a later
/// `anodizer tag rollback` has the exact coordinates required to
/// issue `DELETE https://api.fury.io/<account>/packages/<name>/versions/<version>`
/// against the Fury delete API.
///
/// **CREDENTIAL CONTRACT**: no token fields — push and delete tokens are
/// resolved at publish/rollback time from the env vars named by
/// `push_token_env_var` (default `FURY_PUSH_TOKEN`) and `api_token_env_var`
/// (default `FURY_API_TOKEN`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GemFuryTargetSnapshot {
    /// Per-target label — `<account>/<package>` for log lines.
    pub target: String,
    /// GemFury account name (operator-public; the `<account>` segment of
    /// `https://push.fury.io/<account>`).
    pub account: String,
    /// Package basename pushed (e.g. `mytool_1.2.3_amd64.deb`).
    pub package: String,
    /// Published version (semver string, no `v` prefix).
    pub version: String,
    /// Artifact format as detected from the filename extension
    /// (`deb` / `rpm` / `apk`).
    pub format: String,
    /// Env var NAME the rollback path consults to re-resolve the push
    /// token. NEVER the token VALUE.
    pub push_token_env_var: String,
    /// Env var NAME the rollback path consults to re-resolve the API
    /// (delete) token. NEVER the token VALUE.
    pub api_token_env_var: String,
    /// `true` when `package` is the name the build wrote into the package
    /// (nfpm's `package_name`), `false` when it was derived from the file
    /// name. A delete that answers 404 for a derived name cannot tell an
    /// absent version from a name Fury never used, so the row stays failed.
    #[serde(default)]
    pub package_named: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GemFuryExtra {
    pub gemfury_targets: Vec<GemFuryTargetSnapshot>,
}

/// Operator-public snapshot of a single SchemaStore registration PR — the
/// fork branch anodizer pushed and the upstream it opened the PR against.
/// Stored in [`SchemastoreExtra::schemastore_targets`] so a later
/// `anodizer tag rollback` can find and close the open PR.
///
/// **CREDENTIAL CONTRACT**: no token field — the rollback token is
/// resolved at rollback time from the env var named by `token_env_var`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SchemastoreTargetSnapshot {
    /// Upstream `SchemaStore/schemastore` owner the PR targets.
    pub upstream_owner: String,
    /// Upstream repo name (`schemastore`).
    pub upstream_repo: String,
    /// Login of the fork the branch was pushed to.
    pub fork_owner: String,
    /// Branch pushed to the fork (the PR head).
    pub branch: String,
    /// Env var NAME the rollback path consults for the close-PR token.
    /// NEVER the token VALUE.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env_var: Option<String>,
    /// URL of the pull request opened for this push, when one was opened and
    /// the transport reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SchemastoreExtra {
    pub schemastore_targets: Vec<SchemastoreTargetSnapshot>,
}

/// Operator-public snapshot of a single homebrew-core formula bump — the
/// branch anodizer committed the rewritten formula to and the upstream the
/// PR targets. Stored in [`HomebrewCoreExtra::homebrew_core_targets`] so a
/// later `anodizer tag rollback` can find and close the open PR.
///
/// **CREDENTIAL CONTRACT**: no token field. The rollback resolves its token
/// again at rollback time; [`token_source`](Self::token_source) records only
/// where the bump's token came from, so a rollback that finds none can say
/// so.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(from = "HomebrewCoreTargetWire", into = "HomebrewCoreTargetWire")]
pub struct HomebrewCoreTargetSnapshot {
    /// Formula name that was bumped (e.g. `my-tool`).
    pub formula: String,
    /// Version the formula was bumped to.
    pub version: String,
    /// Owner of the formula repository the PR targets (`Homebrew` for core).
    pub upstream_owner: String,
    /// Name of the formula repository (`homebrew-core` for core).
    pub upstream_repo: String,
    /// Login of the repo the bump branch was pushed to — the fork owner on
    /// the fork+PR path, the upstream owner on the same-repo-branch path.
    pub head_owner: String,
    /// Branch carrying the bump commit (the PR head branch). Empty on the
    /// `direct_commit` path, where the bump reached the base branch.
    pub branch: String,
    /// `true` when the bump was committed straight to the base branch
    /// (`direct_commit: true`) — nothing to close on rollback.
    pub direct_commit: bool,
    /// URL of the opened pull request, when one was opened.
    pub pr_url: Option<String>,
    /// Where the bump's token came from. Never the token value.
    ///
    /// On the wire every source is written as `token_env_var`, the one field
    /// releases up to 0.28.1 read, because those releases refuse a target
    /// with any field they do not know: a variable as its name, and the
    /// other sources as `pull_request.token`, `repository.token` and
    /// `--token`, spellings no variable a publisher reads can have. An older
    /// release reads such a spelling as the name of an unset variable and
    /// goes on to the GitHub variables. A report is decoded back to the same
    /// source, so a report read and written again keeps its source, and an
    /// old and a new record of the same bump are equal.
    ///
    /// Release 0.28.1 prints the field with a `$` in front of it, so its
    /// rollback of a bump recorded here names these spellings as variables:
    /// `($--token / ANODIZER_GITHUB_TOKEN / GITHUB_TOKEN / GH_TOKEN all
    /// unset)`, `$pull_request.token`, `$repository.token`, and `verify
    /// $--token is set` after a 401 or 403. No spelling reads correctly
    /// there: the field is the only
    /// one it accepts, it prints every value as a variable, and a spelling
    /// that names a real variable would make it read that variable.
    pub token_source: Option<TokenSource>,
    /// The file a `direct_commit` bump rewrote, with the blob before and
    /// after it, so a rollback can write the earlier formula back. Absent on
    /// the pull-request path and in a record written before it existed; such
    /// a direct commit is left in place by design. Written only for a direct
    /// commit, so a pull-request record keeps the shape every earlier release
    /// reads.
    pub direct_commit_file: Option<DirectCommitFile>,
}

/// The formula file a homebrew-core `direct_commit` bump rewrote on the base
/// branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DirectCommitFile {
    /// Repository-relative path of the formula file.
    pub path: String,
    /// The base branch the commit reached.
    pub branch: String,
    /// Git blob SHA of the file before the bump.
    pub previous_sha: String,
    /// Git blob SHA of the file the bump wrote.
    pub bumped_sha: String,
}

/// The `token_env_var` spelling of each source that is not a variable.
const TOKEN_SOURCE_SPELLINGS: [(&str, TokenSource); 3] = [
    ("pull_request.token", TokenSource::PullRequestField),
    ("repository.token", TokenSource::RepositoryField),
    ("--token", TokenSource::RunToken),
];

fn token_source_from_wire(name: String) -> TokenSource {
    TOKEN_SOURCE_SPELLINGS
        .iter()
        .find(|(spelling, _)| *spelling == name)
        .map_or(TokenSource::EnvVar(name), |(_, source)| source.clone())
}

fn token_source_to_wire(source: TokenSource) -> String {
    match source {
        TokenSource::EnvVar(name) => name,
        other => TOKEN_SOURCE_SPELLINGS
            .iter()
            .find(|(_, source)| *source == other)
            .map(|(spelling, _)| (*spelling).to_string())
            .unwrap_or_default(),
    }
}

/// The JSON shape of [`HomebrewCoreTargetSnapshot`].
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HomebrewCoreTargetWire {
    formula: String,
    version: String,
    upstream_owner: String,
    upstream_repo: String,
    head_owner: String,
    branch: String,
    direct_commit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_env_var: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    direct_commit_file: Option<DirectCommitFile>,
}

impl From<HomebrewCoreTargetWire> for HomebrewCoreTargetSnapshot {
    fn from(w: HomebrewCoreTargetWire) -> Self {
        Self {
            formula: w.formula,
            version: w.version,
            upstream_owner: w.upstream_owner,
            upstream_repo: w.upstream_repo,
            head_owner: w.head_owner,
            branch: w.branch,
            direct_commit: w.direct_commit,
            pr_url: w.pr_url,
            token_source: w.token_env_var.map(token_source_from_wire),
            direct_commit_file: w.direct_commit_file,
        }
    }
}

impl From<HomebrewCoreTargetSnapshot> for HomebrewCoreTargetWire {
    fn from(s: HomebrewCoreTargetSnapshot) -> Self {
        Self {
            formula: s.formula,
            version: s.version,
            upstream_owner: s.upstream_owner,
            upstream_repo: s.upstream_repo,
            head_owner: s.head_owner,
            branch: s.branch,
            direct_commit: s.direct_commit,
            pr_url: s.pr_url,
            token_env_var: s.token_source.map(token_source_to_wire),
            direct_commit_file: s.direct_commit_file,
        }
    }
}

/// Where a publisher's repository token came from. Recorded in rollback
/// evidence and printed in messages; it never holds the token itself.
///
/// ```
/// use anodizer_core::publish_evidence::TokenSource;
/// assert_eq!(TokenSource::EnvVar("COMMITTER_TOKEN".into()).to_string(), "$COMMITTER_TOKEN");
/// assert_eq!(TokenSource::RepositoryField.to_string(), "`repository.token`");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum TokenSource {
    /// `repository.pull_request.token`, rendered.
    PullRequestField,
    /// `repository.token`, rendered.
    RepositoryField,
    /// The named environment variable.
    EnvVar(String),
    /// The run's GitHub token: `--token`, or the first of
    /// `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN` and `GH_TOKEN` the CLI read at
    /// startup when `--token` is unset, or, when all three are unset, the
    /// GitHub token file or a `GITHUB_TOKEN` line in one of the listed env
    /// files.
    RunToken,
}

impl std::fmt::Display for TokenSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenSource::PullRequestField => f.write_str("`repository.pull_request.token`"),
            TokenSource::RepositoryField => f.write_str("`repository.token`"),
            TokenSource::EnvVar(name) => write!(f, "${name}"),
            TokenSource::RunToken => f.write_str("the run's GitHub token"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HomebrewCoreExtra {
    pub homebrew_core_targets: Vec<HomebrewCoreTargetSnapshot>,
}

/// Typed `extra` payload for [`PublishEvidence`]. Untagged on the wire —
/// each variant's JSON shape matches the prior free-form
/// `serde_json::json!({"<publisher>_targets": [...]})` form so existing
/// consumers of `./dist/run-<id>/report.json` and `summary.json` see no
/// byte-shape change.
///
/// **CREDENTIAL CONTRACT**: every variant's inner struct exposes ONLY
/// operator-public fields. Credential VALUES (token bytes, passwords,
/// SSH key material) have no field to end up in — the type system rejects
/// any future leak attempt at the compile boundary. Per-publisher
/// runtime credentials (resolved from env / config at publish time)
/// live in crate-local `*Target` structs with `#[serde(skip)]`
/// discipline; they convert into the snapshots above at the encode
/// boundary, dropping the secret fields by definition.
///
/// The [`Empty`](Self::Empty) variant covers publishers that have no
/// per-evidence operator-public fields (or that no-op'd the run).
/// Serializes as `null` on the wire and is the deserialization
/// fallback for the same shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, strum::EnumCount)]
#[serde(untagged)]
pub enum PublishEvidenceExtra {
    Homebrew(HomebrewExtra),
    Scoop(ScoopExtra),
    Nix(NixExtra),
    Winget(WingetExtra),
    Chocolatey(ChocolateyExtra),
    Krew(KrewExtra),
    Aur(AurExtra),
    AurSource(AurSourceExtra),
    Mcp(McpExtra),
    Dockerhub(DockerhubExtra),
    Cargo(CargoExtra),
    Artifactory(ArtifactoryExtra),
    Cloudsmith(CloudsmithExtra),
    Blob(BlobExtra),
    Snapcraft(SnapcraftExtra),
    GithubRelease(GithubReleaseExtra),
    Npm(NpmExtra),
    GemFury(GemFuryExtra),
    Iru(IruExtra),
    Pypi(PypiExtra),
    Schemastore(SchemastoreExtra),
    HomebrewCore(HomebrewCoreExtra),
    /// Default for publishers with no per-evidence operator-public fields,
    /// or for runs that no-op'd. Serializes as JSON `null`.
    #[default]
    Empty,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishEvidence {
    pub schema_version: u32,
    pub publisher: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_ref: Option<String>,
    pub artifact_paths: Vec<PathBuf>,
    /// Content-hash snapshot (artifact NAME → `sha256:<hex>`) taken from
    /// each in-scope [`crate::artifact::Artifact`]'s `Checksum` metadata
    /// at publish time. Used by the ledger fast-path: a later reconcile
    /// consults this map to tell "rebuilt identical bytes" (safe to
    /// short-circuit) apart from "rebuilt different bytes, same version"
    /// (must fall through to the network probe). `#[serde(default)]` so
    /// v1 `summary.json` files written before this field existed still
    /// deserialize — a reader that hard-failed on a missing field would
    /// silently degrade every reconcile to a network round-trip.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub artifact_digests: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nondeterministic: Option<String>,
    /// Operator-public metadata for the publisher run.
    ///
    /// **CREDENTIAL CONTRACT**: this field is persisted to
    /// `./dist/run-<id>/report.json`, summarised in `summary.json`, and
    /// may be attached to the GitHub Release body via the announce
    /// stage. It carries only operator-public identifiers (URLs,
    /// env-var NAMES, PR numbers, tag strings, branch names). Token
    /// VALUES, private keys, passwords, OAuth secrets, SSH key
    /// material have no variant field to end up in — the
    /// [`PublishEvidenceExtra`] enum's per-variant struct list is the
    /// schema, and serde rejects fields it does not name.
    ///
    /// Per-publisher rollback state (runtime-only credentials read
    /// from env / config at publish time) lives in crate-local
    /// `*Target` structs with `#[serde(skip)]` discipline; those
    /// convert into the [`PublishEvidenceExtra`] variant snapshots at
    /// the encode boundary, dropping the secret fields by definition.
    #[serde(default, deserialize_with = "deserialize_extra_compat")]
    pub extra: PublishEvidenceExtra,
}

/// Deserialize the `extra:` field with backwards-compatibility for
/// reports written before the typed [`PublishEvidenceExtra`] enum
/// published. Those reports carried `extra: {}` (an empty object) where
/// the typed enum's [`Empty`](PublishEvidenceExtra::Empty) variant
/// serializes as `null`. With `#[serde(untagged)]` neither null nor
/// the typed struct variants match `{}`, so a literal `{}` from an
/// older report fails to deserialize. This shim coerces null and `{}`
/// to `Empty`; any other shape goes through the normal untagged
/// dispatch.
fn deserialize_extra_compat<'de, D>(deserializer: D) -> Result<PublishEvidenceExtra, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(PublishEvidenceExtra::Empty);
    }
    if let Some(map) = value.as_object()
        && map.is_empty()
    {
        return Ok(PublishEvidenceExtra::Empty);
    }
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

/// Append to `into` every element of `from` it does not already hold.
fn union_into<T: PartialEq + Clone>(into: &mut Vec<T>, from: &[T]) {
    for item in from {
        if !into.contains(item) {
            into.push(item.clone());
        }
    }
}

impl PublishEvidence {
    /// Whether this evidence names work the run committed — something a
    /// rollback could act on.
    ///
    /// A typed `extra` answers through its own list, so an empty list is no
    /// work whatever `primary_ref` says. Three kinds list entries that are
    /// not this run's work: a PyPI file the index already held
    /// (`skipped_existing`), a snap entry with no uploaded revision and an
    /// Iru Custom App found already in place (`IruMode::Existing`).
    pub fn records_published_work(&self) -> bool {
        use PublishEvidenceExtra as E;
        match &self.extra {
            E::Empty => self.primary_ref.is_some() || !self.artifact_paths.is_empty(),
            E::Homebrew(x) => !x.homebrew_targets.is_empty(),
            E::Scoop(x) => !x.scoop_targets.is_empty(),
            E::Nix(x) => !x.nix_targets.is_empty(),
            E::Winget(x) => !x.winget_targets.is_empty(),
            E::Chocolatey(x) => !x.chocolatey_targets.is_empty(),
            E::Krew(x) => !x.krew_targets.is_empty(),
            E::Aur(x) => !x.aur_our_targets.is_empty(),
            E::AurSource(x) => !x.aur_source_targets.is_empty(),
            E::Mcp(x) => !x.mcp_targets.is_empty(),
            E::Dockerhub(x) => !x.dockerhub_targets.is_empty(),
            E::Cargo(x) => !x.cargo_yank_targets.is_empty(),
            E::Artifactory(x) => !x.artifactory_targets.is_empty(),
            E::Cloudsmith(x) => !x.cloudsmith_targets.is_empty(),
            E::Blob(x) => !x.blob_targets.is_empty(),
            E::Snapcraft(x) => x.snapcraft_targets.iter().any(|t| t.revision.is_some()),
            E::GithubRelease(x) => !x.github_release_targets.is_empty(),
            E::Npm(x) => !x.npm_targets.is_empty(),
            E::GemFury(x) => !x.gemfury_targets.is_empty(),
            E::Iru(x) => x.iru_targets.iter().any(|t| t.mode != IruMode::Existing),
            E::Pypi(x) => x.pypi_files.iter().any(|f| !f.skipped_existing),
            E::Schemastore(x) => !x.schemastore_targets.is_empty(),
            E::HomebrewCore(x) => !x.homebrew_core_targets.is_empty(),
        }
    }

    /// Fold what an earlier run of the same release recorded into this
    /// run's evidence, returning whether the two could be combined.
    ///
    /// Two records of the same kind combine into one list holding each
    /// entry once. A re-run publishes only what the earlier run left
    /// missing, so without the union its record would name a part of the
    /// release and a rollback would leave the rest behind. A tap entry
    /// carries the commit it pushed, so two pushes to one tap are two
    /// entries and each is reverted by its own sha.
    ///
    /// Records of different kinds, and a record with no typed list, return
    /// `false` and are left alone; the caller keeps the earlier row beside
    /// this one. A record equal to this one is already held and returns
    /// `true`.
    pub fn absorb_prior(&mut self, prior: &PublishEvidence) -> bool {
        use PublishEvidenceExtra as E;
        // The same record read back (the pipeline end rewriting what the
        // publish stage wrote) adds nothing and is not a second row.
        if *self == *prior {
            return true;
        }
        match (&mut self.extra, &prior.extra) {
            (E::Blob(mine), E::Blob(theirs)) => {
                for earlier in &theirs.blob_targets {
                    let same_object = |t: &&mut BlobTargetSnapshot| {
                        (&t.provider, &t.bucket, &t.key, &t.region, &t.endpoint)
                            == (
                                &earlier.provider,
                                &earlier.bucket,
                                &earlier.key,
                                &earlier.region,
                                &earlier.endpoint,
                            )
                    };
                    match mine.blob_targets.iter_mut().find(same_object) {
                        // The earliest write of the release is the one that
                        // saw whether the key existed before it.
                        Some(t) => t.overwrote = earlier.overwrote,
                        None => mine.blob_targets.push(earlier.clone()),
                    }
                }
            }
            (E::Homebrew(m), E::Homebrew(t)) => {
                union_into(&mut m.homebrew_targets, &t.homebrew_targets)
            }
            (E::Scoop(m), E::Scoop(t)) => union_into(&mut m.scoop_targets, &t.scoop_targets),
            (E::Nix(m), E::Nix(t)) => union_into(&mut m.nix_targets, &t.nix_targets),
            (E::Winget(m), E::Winget(t)) => union_into(&mut m.winget_targets, &t.winget_targets),
            (E::Chocolatey(m), E::Chocolatey(t)) => {
                union_into(&mut m.chocolatey_targets, &t.chocolatey_targets)
            }
            (E::Krew(m), E::Krew(t)) => union_into(&mut m.krew_targets, &t.krew_targets),
            (E::Aur(m), E::Aur(t)) => union_into(&mut m.aur_our_targets, &t.aur_our_targets),
            (E::AurSource(m), E::AurSource(t)) => {
                union_into(&mut m.aur_source_targets, &t.aur_source_targets)
            }
            (E::Mcp(m), E::Mcp(t)) => union_into(&mut m.mcp_targets, &t.mcp_targets),
            (E::Dockerhub(m), E::Dockerhub(t)) => {
                union_into(&mut m.dockerhub_targets, &t.dockerhub_targets)
            }
            (E::Cargo(m), E::Cargo(t)) => {
                union_into(&mut m.cargo_yank_targets, &t.cargo_yank_targets)
            }
            (E::Artifactory(m), E::Artifactory(t)) => {
                union_into(&mut m.artifactory_targets, &t.artifactory_targets)
            }
            (E::Cloudsmith(m), E::Cloudsmith(t)) => {
                union_into(&mut m.cloudsmith_targets, &t.cloudsmith_targets)
            }
            (E::Snapcraft(m), E::Snapcraft(t)) => {
                union_into(&mut m.snapcraft_targets, &t.snapcraft_targets)
            }
            (E::GithubRelease(m), E::GithubRelease(t)) => {
                union_into(&mut m.github_release_targets, &t.github_release_targets)
            }
            (E::Npm(m), E::Npm(t)) => union_into(&mut m.npm_targets, &t.npm_targets),
            (E::GemFury(m), E::GemFury(t)) => {
                union_into(&mut m.gemfury_targets, &t.gemfury_targets)
            }
            (E::Iru(m), E::Iru(t)) => union_into(&mut m.iru_targets, &t.iru_targets),
            (E::Pypi(m), E::Pypi(t)) => union_into(&mut m.pypi_files, &t.pypi_files),
            (E::Schemastore(m), E::Schemastore(t)) => {
                union_into(&mut m.schemastore_targets, &t.schemastore_targets)
            }
            (E::HomebrewCore(m), E::HomebrewCore(t)) => {
                union_into(&mut m.homebrew_core_targets, &t.homebrew_core_targets)
            }
            _ => return false,
        }
        union_into(&mut self.artifact_paths, &prior.artifact_paths);
        if self.primary_ref.is_none() {
            self.primary_ref = prior.primary_ref.clone();
        }
        true
    }

    /// Version of the evidence wire format. Operators reading the
    /// constant know whether their installed anodizer matches the
    /// producer that wrote a given `report.json` blob; a format change
    /// bumps this alongside the corresponding decoder update.
    pub const CURRENT_SCHEMA_VERSION: u32 = 2;

    pub fn new(publisher: impl Into<String>) -> Self {
        Self {
            schema_version: Self::CURRENT_SCHEMA_VERSION,
            publisher: publisher.into(),
            primary_ref: None,
            artifact_paths: Vec::new(),
            artifact_digests: BTreeMap::new(),
            nondeterministic: None,
            extra: PublishEvidenceExtra::Empty,
        }
    }
}

#[cfg(test)]
mod tests;
