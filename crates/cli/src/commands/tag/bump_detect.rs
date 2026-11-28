use super::*;

pub(crate) fn get_messages_for_bump(
    workspace_root: &Path,
    cfg: &ResolvedConfig,
    prev_tag: Option<&str>,
    path: Option<&str>,
) -> Result<Vec<git::ReleaseMessage>> {
    let expand = cfg.expand_squash_merges;
    match cfg.branch_history.as_str() {
        "last" => match path {
            Some(p) => git::get_last_commit_messages_path_in(workspace_root, 1, p, expand),
            None => git::get_last_commit_messages_in(workspace_root, 1, expand),
        },
        "full" | "compare" => match (prev_tag, path) {
            (Some(tag), Some(p)) => {
                git::get_commit_messages_between_path_in(workspace_root, tag, "HEAD", p, expand)
            }
            (Some(tag), None) => {
                git::get_commit_messages_between_in(workspace_root, tag, "HEAD", expand)
            }
            (None, Some(p)) => {
                git::get_last_commit_messages_path_in(workspace_root, 500, p, expand)
            }
            (None, None) => git::get_last_commit_messages_in(workspace_root, 500, expand),
        },
        other => {
            refuse!("unknown branch_history mode: {}", other);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BumpKind {
    Major,
    Minor,
    Patch,
    None,
}

/// The bump as a commit token names it: `major`, `minor`, `patch` or `none`.
impl std::fmt::Display for BumpKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            BumpKind::Major => "major",
            BumpKind::Minor => "minor",
            BumpKind::Patch => "patch",
            BumpKind::None => "none",
        })
    }
}

/// The layer of the resolution order that decided a bump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BumpLayer {
    /// A major, minor or patch token in a subject.
    Token,
    /// The none token, which held back every inferred bump.
    Veto,
    /// A conventional-commit type.
    Conventional,
    /// `default_bump`, read when nothing above decided.
    Default,
}

/// A commit named in a bump reason: its short hash and subject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommitRef {
    pub short_sha: String,
    pub subject: String,
}

impl CommitRef {
    fn of(message: &git::ReleaseMessage) -> Self {
        CommitRef {
            short_sha: message.short_sha.clone(),
            subject: message.subject().to_string(),
        }
    }
}

/// A bump and why: the one reading of a commit window's release signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BumpDecision {
    /// The bump to cut, pre-major demotion applied to an inferred bump.
    pub kind: BumpKind,
    pub layer: BumpLayer,
    /// The commits whose subject carries the none token.
    pub vetoed_by: Vec<CommitRef>,
    /// Under the veto, the bump the layers below it would have cut (demoted
    /// as that bump would have been); `None` when they asked for nothing.
    pub held_back: BumpKind,
    /// The conventional commits asking for the strongest inferred bump, under
    /// the veto or the conventional layer. Empty when `default_bump` supplied
    /// the bump.
    pub asked_by: Vec<CommitRef>,
    /// How many commits the window holds (a squash merge's listed subjects
    /// count with their commit).
    pub commits: usize,
}

/// The release tokens and fallback a decision reads.
#[derive(Clone, Copy)]
pub(crate) struct BumpTokens<'a> {
    pub major: &'a str,
    pub minor: &'a str,
    pub patch: &'a str,
    pub none: &'a str,
    pub default_bump: &'a str,
}

impl<'a> BumpTokens<'a> {
    pub(crate) fn of(cfg: &'a ResolvedConfig) -> Self {
        BumpTokens {
            major: &cfg.major_string_token,
            minor: &cfg.minor_string_token,
            patch: &cfg.patch_string_token,
            none: &cfg.none_string_token,
            default_bump: &cfg.default_bump,
        }
    }
}

/// Decide the bump for a commit window and say why, pre-major demotion
/// applied to an inferred bump.
///
/// A bump driven by an explicit major/minor/patch token is operator intent
/// and is returned untouched. A bump derived from the conventional-commit
/// layer or the `default_bump` fallback is subject to [`demote_pre_major`]
/// when the governing major (from `prev_tag`, or `0` when there is no prior
/// tag) is still `0`. The tagging paths, the release preflight's plan and
/// `anodizer bump` all read the bump from here.
pub(crate) fn decide_bump(
    messages: &[git::ReleaseMessage],
    cfg: &ResolvedConfig,
    prev_tag: Option<&str>,
) -> BumpDecision {
    let mut decision = decide_bump_undemoted(messages, BumpTokens::of(cfg));
    if decision.layer != BumpLayer::Token {
        let base_major = prev_tag
            .and_then(|t| tag_version(cfg, t))
            .map_or(0, |sv| sv.major);
        let demote = |bump| {
            demote_pre_major(
                bump,
                base_major,
                cfg.bump_minor_pre_major,
                cfg.bump_patch_for_minor_pre_major,
            )
        };
        decision.kind = demote(decision.kind);
        decision.held_back = demote(decision.held_back);
    }
    decision
}

/// Whole-word (not substring) token match: a token counts only when it appears
/// as a standalone whitespace-separated word, so a `#none` in prose
/// (`"revert the #none commit"`) or a word like `#handsome` does not trigger it.
pub(crate) fn message_has_token(msg: &str, token: &str) -> bool {
    // Only the subject carries a token: a body that quotes `#none` in prose
    // must not hold the release, and under `expand_squash_merges` a squashed
    // PR's bullets arrive as messages of their own.
    msg.lines()
        .next()
        .unwrap_or("")
        .split(|c: char| c.is_whitespace())
        .any(|w| w == token)
}

/// SemVer "major version zero" demotion (release-please's `bump-minor-pre-major`
/// / `bump-patch-for-minor-pre-major`). While `base_major == 0` the public API
/// is unstable, so an inferred breaking change need not force `1.0.0` and an
/// inferred feature need not force a minor.
///
/// - `bump_minor_pre_major`: [`BumpKind::Major`] → [`BumpKind::Minor`]
/// - `bump_patch_for_minor_pre_major`: [`BumpKind::Minor`] → [`BumpKind::Patch`]
///
/// The two axes are independent (a breaking change is governed by the first,
/// a feature by the second — no cascade). Once `base_major >= 1` the project
/// has committed to a stable API, so both toggles are inert.
pub(crate) fn demote_pre_major(
    bump: BumpKind,
    base_major: u64,
    bump_minor_pre_major: bool,
    bump_patch_for_minor_pre_major: bool,
) -> BumpKind {
    if base_major != 0 {
        return bump;
    }
    match bump {
        BumpKind::Major if bump_minor_pre_major => BumpKind::Minor,
        BumpKind::Minor if bump_patch_for_minor_pre_major => BumpKind::Patch,
        other => other,
    }
}

/// The resolution order, highest precedence first:
/// 1. Explicit bump tokens major > minor > patch — operator intent, always
///    wins. The none token is deliberately NOT in this layer.
/// 2. The none token — operator intent too: anywhere in the range it vetoes
///    every INFERRED bump below it, so commits can be pushed without
///    releasing. Only an explicit major/minor/patch token outranks it.
/// 3. Conventional-commit markers when no token matched — a line containing
///    `BREAKING CHANGE` or a `<type>!:` shorthand → major, `feat:` → minor,
///    `fix:` / `perf:` / `revert:` → patch. A message that starts with
///    `chore:` / `docs:` / `style:` / `refactor:` / `test:` / `build:` /
///    `ci:` is NOT release-worthy, so it contributes nothing.
/// 4. `default_bump` fallback when nothing above matched (default `none`:
///    chore-only ranges no-op; set `patch`/`minor` to release every range).
///
/// Layers 3 and 4 are read under a veto too, so the decision can name the
/// bump the veto held back.
pub(crate) fn decide_bump_undemoted(
    messages: &[git::ReleaseMessage],
    tokens: BumpTokens<'_>,
) -> BumpDecision {
    let carrying = |token: &str| -> Vec<CommitRef> {
        messages
            .iter()
            .filter(|m| message_has_token(&m.text, token))
            .map(CommitRef::of)
            .collect()
    };
    let commits = count_commits(messages);
    let explicit = [
        (tokens.major, BumpKind::Major),
        (tokens.minor, BumpKind::Minor),
        (tokens.patch, BumpKind::Patch),
    ]
    .into_iter()
    .find(|(token, _)| !carrying(token).is_empty());

    let (inferred, asked_by) = match strongest_conventional(messages) {
        Some((kind, asked_by)) => (kind, asked_by),
        None => (default_bump_kind(tokens.default_bump), Vec::new()),
    };
    let inferred_layer = if asked_by.is_empty() {
        BumpLayer::Default
    } else {
        BumpLayer::Conventional
    };

    if let Some((_, kind)) = explicit {
        return BumpDecision {
            kind,
            layer: BumpLayer::Token,
            vetoed_by: Vec::new(),
            held_back: BumpKind::None,
            asked_by: Vec::new(),
            commits,
        };
    }
    // The veto is read before the inferred layers: a `fix:` beside a
    // `ci: …` subject carrying it used to cut a patch release the operator
    // had asked to hold.
    let vetoed_by = carrying(tokens.none);
    if !vetoed_by.is_empty() {
        return BumpDecision {
            kind: BumpKind::None,
            layer: BumpLayer::Veto,
            vetoed_by,
            held_back: inferred,
            asked_by,
            commits,
        };
    }
    BumpDecision {
        kind: inferred,
        layer: inferred_layer,
        vetoed_by,
        held_back: BumpKind::None,
        asked_by,
        commits,
    }
}

/// An unrecognized `default_bump` fails safe to no release rather than a
/// surprise bump.
fn default_bump_kind(default_bump: &str) -> BumpKind {
    match default_bump {
        "major" => BumpKind::Major,
        "minor" => BumpKind::Minor,
        "patch" => BumpKind::Patch,
        _ => BumpKind::None,
    }
}

fn count_commits(messages: &[git::ReleaseMessage]) -> usize {
    let mut count = 0;
    let mut last: Option<&str> = None;
    for message in messages {
        if message.short_sha.is_empty() || last != Some(message.short_sha.as_str()) {
            count += 1;
        }
        last = Some(message.short_sha.as_str());
    }
    count
}

/// The strongest conventional bump in the window and the commits asking for
/// it.
pub(crate) fn strongest_conventional(
    messages: &[git::ReleaseMessage],
) -> Option<(BumpKind, Vec<CommitRef>)> {
    let classified: Vec<(anodizer_core::git::ConventionalLevel, &git::ReleaseMessage)> = messages
        .iter()
        .filter_map(|m| anodizer_core::git::classify_commit(&m.text).map(|level| (level, m)))
        .collect();
    let strongest = classified.iter().map(|(level, _)| *level).max()?;
    let asked_by = classified
        .iter()
        .filter(|(level, _)| *level == strongest)
        .map(|(_, m)| CommitRef::of(m))
        .collect();
    Some((conventional_kind(strongest), asked_by))
}

fn conventional_kind(level: anodizer_core::git::ConventionalLevel) -> BumpKind {
    use anodizer_core::git::ConventionalLevel;
    match level {
        ConventionalLevel::Major => BumpKind::Major,
        ConventionalLevel::Minor => BumpKind::Minor,
        ConventionalLevel::Patch => BumpKind::Patch,
    }
}

/// Apply a bump to semver components. Returns (major, minor, patch).
pub(crate) fn apply_bump(major: u64, minor: u64, patch: u64, bump: &BumpKind) -> (u64, u64, u64) {
    match bump {
        BumpKind::Major => (major + 1, 0, 0),
        BumpKind::Minor => (major, minor + 1, 0),
        BumpKind::Patch => (major, minor, patch + 1),
        BumpKind::None => (major, minor, patch),
    }
}

/// The bump `anodizer tag` would cut for one crate's commit window, read with
/// the tag settings of `config` (the defaults when there is none).
pub(crate) struct CrateBump {
    pub decision: BumpDecision,
    /// The skip reason `tag` prints for a window the none token held back.
    pub veto_reason: Option<String>,
    pub default_bump: String,
}

/// [`decide_bump`] for a crate in the tag family `tag_prefix`, its window read
/// over the whole range since `prev_tag` (`anodizer bump` reads no
/// `branch_history`). `version_flag` is the remedy the veto reason names
/// besides a token commit.
pub(crate) fn decide_crate_bump(
    messages: &[git::ReleaseMessage],
    config: Option<&Config>,
    tag_prefix: &str,
    prev_tag: Option<&str>,
    version_flag: &str,
) -> CrateBump {
    let default_config = Config::default();
    let mut cfg =
        ResolvedConfig::from_config(config.unwrap_or(&default_config), &TagOpts::default());
    cfg.tag_prefix = tag_prefix.to_string();
    cfg.branch_history = "compare".to_string();
    let decision = decide_bump(messages, &cfg, prev_tag);
    let veto_reason = (decision.layer == BumpLayer::Veto).then(|| {
        NoCut::NoBump {
            decision: &decision,
            prev_tag,
            version_flag: Some(version_flag),
        }
        .reason(&cfg)
    });
    CrateBump {
        veto_reason,
        default_bump: cfg.default_bump.clone(),
        decision,
    }
}
