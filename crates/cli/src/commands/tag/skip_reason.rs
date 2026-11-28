use super::*;
use anodizer_core::text::count_noun;

/// How many commits or subjects a skip line names before it counts the rest.
const SHOWN: usize = 3;

/// Why a tag run cut nothing.
pub(crate) enum NoCut<'a> {
    /// HEAD is the previous tag's commit, or nothing changed since it.
    NoChanges { since: Option<&'a str> },
    /// The commit window asked for no release and the manifest is not ahead.
    NoBump {
        decision: &'a BumpDecision,
        prev_tag: Option<&'a str>,
        /// The flags that tag one version past the veto (`--version`,
        /// `--crate a --version`); `None` where the run takes no `--version`.
        version_flag: Option<&'a str>,
    },
    /// The checked-out branch is not one of `release_branches`.
    NotReleaseBranch {
        branch: &'a str,
        release_branches: &'a [String],
    },
}

impl NoCut<'_> {
    /// The reason, in the token spellings the config sets.
    pub(crate) fn reason(&self, cfg: &ResolvedConfig) -> String {
        match self {
            NoCut::NoChanges { since: Some(tag) } => format!("no changes since {tag}"),
            NoCut::NoChanges { since: None } => "no changes".to_string(),
            NoCut::NotReleaseBranch {
                branch,
                release_branches,
            } => format!(
                "branch '{branch}' is not a release branch (release_branches: {})",
                release_branches.join(", ")
            ),
            NoCut::NoBump {
                decision,
                prev_tag,
                version_flag,
            } => {
                let window = Window {
                    prev_tag: *prev_tag,
                    last_only: cfg.branch_history == "last",
                };
                no_bump_reason(decision, window, *version_flag, cfg)
            }
        }
    }

    /// `skipped tag — <reason>`, the line a run that cut nothing prints.
    pub(crate) fn line(&self, cfg: &ResolvedConfig) -> String {
        format!("skipped tag — {}", self.reason(cfg))
    }

    /// The per-crate form, naming the crates of the group:
    /// `skipped tag for crate 'a' — <reason>`.
    pub(crate) fn crate_line(&self, cfg: &ResolvedConfig, crates: &[&str]) -> String {
        let named = match crates {
            [one] => format!("crate '{one}'"),
            many => format!(
                "crates {}",
                many.iter()
                    .map(|c| format!("'{c}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        format!("skipped tag for {named} — {}", self.reason(cfg))
    }
}

/// The commits a bump read: the range since the previous tag, the last
/// commit alone (`branch_history: last`), or the history when no tag exists.
#[derive(Clone, Copy)]
struct Window<'a> {
    prev_tag: Option<&'a str>,
    last_only: bool,
}

impl Window<'_> {
    /// `3 commits since v0.3.0`, `the last commit`, `3 commits`.
    fn commits(&self, n: usize) -> String {
        match (self.last_only, self.prev_tag) {
            (true, _) => "the last commit".to_string(),
            (false, Some(tag)) => format!("{} since {tag}", count_noun(n, "commit", "commits")),
            (false, None) => count_noun(n, "commit", "commits"),
        }
    }

    fn plural(&self, n: usize) -> bool {
        !self.last_only && n != 1
    }

    /// `of v0.3.0` when a previous tag exists.
    fn ahead_of(&self) -> String {
        self.prev_tag
            .map(|t| format!(" of {t}"))
            .unwrap_or_default()
    }
}

fn no_bump_reason(
    decision: &BumpDecision,
    window: Window<'_>,
    version_flag: Option<&str>,
    cfg: &ResolvedConfig,
) -> String {
    if decision.layer != BumpLayer::Veto {
        let among = if window.last_only {
            "the last commit is not release-worthy".to_string()
        } else {
            format!(
                "no release-worthy commit among {}",
                window.commits(decision.commits)
            )
        };
        return format!(
            "{among}, default_bump is {}, and Cargo.toml is not ahead{}",
            cfg.default_bump,
            window.ahead_of()
        );
    }
    let vetoers = listed(
        decision
            .vetoed_by
            .iter()
            .map(|c| {
                if c.short_sha.is_empty() {
                    format!("\"{}\"", c.subject)
                } else {
                    format!("{} \"{}\"", c.short_sha, c.subject)
                }
            })
            .collect(),
    );
    let carries = if decision.vetoed_by.len() == 1 {
        "carries"
    } else {
        "carry"
    };
    let none = &cfg.none_string_token;
    if decision.held_back == BumpKind::None {
        let asks = if window.last_only {
            "and the last commit asks for no release".to_string()
        } else {
            match window.prev_tag {
                Some(tag) => format!("and no commit since {tag} asks for a release"),
                None => "and no commit asks for a release".to_string(),
            }
        };
        return format!("{vetoers} {carries} {none}, {asks}");
    }
    let asked = if decision.asked_by.is_empty() {
        "default_bump asks for".to_string()
    } else {
        let n = decision.asked_by.len();
        let verb = if window.plural(n) { "ask" } else { "asks" };
        let subjects = listed(
            decision
                .asked_by
                .iter()
                .map(|c| format!("\"{}\"", c.subject))
                .collect(),
        );
        format!("{} {verb} for ({subjects})", window.commits(n))
    };
    let tokens = format!(
        "{}, {} or {}",
        cfg.patch_string_token, cfg.minor_string_token, cfg.major_string_token
    );
    let remedy = match version_flag {
        Some(flag) => format!("push a commit carrying {tokens}, or pass {flag}"),
        None => format!("push a commit carrying {tokens}"),
    };
    format!(
        "{vetoers} {carries} {none}, which holds back the {} release {asked}; to release, {remedy}",
        decision.held_back,
    )
}

/// `a`, `a and b`, `a, b and c`, `a, b, c and 2 more`.
fn listed(items: Vec<String>) -> String {
    let rest = items.len().saturating_sub(SHOWN);
    let mut shown: Vec<String> = items.into_iter().take(SHOWN).collect();
    if rest > 0 {
        shown.push(format!("{rest} more"));
    }
    match shown.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, head)) => format!("{} and {last}", head.join(", ")),
    }
}
