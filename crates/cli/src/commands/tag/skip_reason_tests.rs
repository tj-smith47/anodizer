use super::*;

fn cfg_of(tag: TagConfig) -> ResolvedConfig {
    ResolvedConfig::from_config(
        &Config {
            tag: Some(tag),
            ..Default::default()
        },
        &TagOpts::default(),
    )
}

fn default_cfg() -> ResolvedConfig {
    cfg_of(TagConfig::default())
}

/// [`decide_bump`] with the demotion read from the previous tag alone.
fn decide(
    messages: &[git::ReleaseMessage],
    cfg: &ResolvedConfig,
    prev_tag: Option<&str>,
) -> BumpDecision {
    decide_bump(messages, cfg, bump_base_major(cfg, prev_tag, None))
}

fn msgs(commits: &[(&str, &str)]) -> Vec<git::ReleaseMessage> {
    commits
        .iter()
        .map(|(sha, text)| git::ReleaseMessage {
            short_sha: sha.to_string(),
            text: text.to_string(),
        })
        .collect()
}

fn refs(commits: &[(&str, &str)]) -> Vec<CommitRef> {
    commits
        .iter()
        .map(|(sha, subject)| CommitRef {
            short_sha: sha.to_string(),
            subject: subject.to_string(),
        })
        .collect()
}

const CFGD_SHAPE: &[(&str, &str)] = &[
    ("4f1112c", "ci: pin the runner image #none"),
    ("c3c3c3c", "fix: c"),
    ("b2b2b2b", "fix: b"),
    ("a1a1a1a", "fix: a"),
];

#[test]
fn a_token_decides_and_is_named_as_the_token_layer() {
    let d = decide(
        &msgs(&[("aaaaaaa", "fix: a"), ("bbbbbbb", "chore: b #minor")]),
        &default_cfg(),
        Some("v1.0.0"),
    );
    assert_eq!((d.kind, d.layer), (BumpKind::Minor, BumpLayer::Token));
    assert!(d.vetoed_by.is_empty());
}

#[test]
fn the_veto_names_its_commit_the_bump_it_held_back_and_the_commits_asking() {
    let d = decide(&msgs(CFGD_SHAPE), &default_cfg(), Some("v0.3.0"));
    assert_eq!(
        d,
        BumpDecision {
            kind: BumpKind::None,
            undemoted: BumpKind::None,
            layer: BumpLayer::Veto,
            vetoed_by: refs(&[("4f1112c", "ci: pin the runner image #none")]),
            held_back: BumpKind::Patch,
            asked_by: refs(&[
                ("c3c3c3c", "fix: c"),
                ("b2b2b2b", "fix: b"),
                ("a1a1a1a", "fix: a")
            ]),
            commits: 4,
        }
    );
}

#[test]
fn a_veto_over_default_bump_holds_back_what_default_bump_asks_for() {
    let cfg = cfg_of(TagConfig {
        default_bump: Some("patch".to_string()),
        ..Default::default()
    });
    let d = decide(
        &msgs(&[("aaaaaaa", "chore: a #none")]),
        &cfg,
        Some("v1.0.0"),
    );
    assert_eq!((d.layer, d.held_back), (BumpLayer::Veto, BumpKind::Patch));
    assert!(d.asked_by.is_empty());
}

#[test]
fn a_veto_holding_nothing_back_reads_none() {
    let d = decide(
        &msgs(&[("aaaaaaa", "chore: a #none"), ("bbbbbbb", "docs: b")]),
        &default_cfg(),
        Some("v1.0.0"),
    );
    assert_eq!((d.layer, d.held_back), (BumpLayer::Veto, BumpKind::None));
}

#[test]
fn the_held_back_bump_is_demoted_as_the_bump_itself_would_be() {
    let cfg = cfg_of(TagConfig {
        bump_minor_pre_major: Some(true),
        ..Default::default()
    });
    let d = decide(
        &msgs(&[("aaaaaaa", "feat!: a"), ("bbbbbbb", "ci: b #none")]),
        &cfg,
        Some("v0.4.0"),
    );
    assert_eq!(d.held_back, BumpKind::Minor);
}

#[test]
fn the_conventional_layer_names_the_commits_of_the_strongest_type() {
    let d = decide(
        &msgs(&[("aaaaaaa", "fix: a"), ("bbbbbbb", "feat: b")]),
        &default_cfg(),
        Some("v1.0.0"),
    );
    assert_eq!(
        (d.kind, d.layer),
        (BumpKind::Minor, BumpLayer::Conventional)
    );
    assert_eq!(d.asked_by, refs(&[("bbbbbbb", "feat: b")]));
}

#[test]
fn default_bump_decides_a_window_with_no_release_worthy_commit() {
    let d = decide(
        &msgs(&[("aaaaaaa", "chore: a")]),
        &default_cfg(),
        Some("v1.0.0"),
    );
    assert_eq!((d.kind, d.layer), (BumpKind::None, BumpLayer::Default));
}

#[test]
fn a_squash_merges_listed_subjects_count_with_their_commit() {
    let d = decide(
        &msgs(&[
            ("aaaaaaa", "feat: squash (#1)"),
            ("aaaaaaa", "fix: inner"),
            ("bbbbbbb", "chore: x"),
        ]),
        &default_cfg(),
        Some("v1.0.0"),
    );
    assert_eq!(d.commits, 2);
}

#[test]
fn the_veto_line_names_the_commit_the_held_back_bump_and_the_remedy() {
    let cfg = default_cfg();
    let d = decide(&msgs(CFGD_SHAPE), &cfg, Some("v0.3.0"));
    let skip = NoCut::NoBump {
        decision: &d,
        prev_tag: Some("v0.3.0"),
        version_flag: Some("--version"),
    };
    assert_eq!(
        skip.line(&cfg),
        "skipped tag — 4f1112c \"ci: pin the runner image #none\" carries #none, which holds \
         back the patch release 3 commits since v0.3.0 ask for (\"fix: c\", \"fix: b\" and \
         \"fix: a\"); to release, push a commit carrying #patch, #minor or #major, or pass \
         --version"
    );
}

#[test]
fn every_line_spells_the_tokens_the_config_sets() {
    let cfg = cfg_of(TagConfig {
        none_string_token: Some("[hold]".to_string()),
        patch_string_token: Some("[fix]".to_string()),
        minor_string_token: Some("[feat]".to_string()),
        major_string_token: Some("[break]".to_string()),
        ..Default::default()
    });
    let d = decide(
        &msgs(&[("aaaaaaa", "ci: x [hold]"), ("bbbbbbb", "fix: y")]),
        &cfg,
        Some("v1.0.0"),
    );
    let line = NoCut::NoBump {
        decision: &d,
        prev_tag: Some("v1.0.0"),
        version_flag: Some("--version"),
    }
    .line(&cfg);
    assert_eq!(
        line,
        "skipped tag — aaaaaaa \"ci: x [hold]\" carries [hold], which holds back the patch \
         release 1 commit since v1.0.0 asks for (\"fix: y\"); to release, push a commit \
         carrying [fix], [feat] or [break], or pass --version"
    );
    assert!(!line.contains('#'));
}

#[test]
fn a_veto_holding_nothing_and_default_bump_name_their_window() {
    let cfg = default_cfg();
    let held_nothing = decide(
        &msgs(&[("aaaaaaa", "ci: a #none"), ("bbbbbbb", "ci: b #none")]),
        &cfg,
        Some("v1.0.0"),
    );
    assert_eq!(
        NoCut::NoBump {
            decision: &held_nothing,
            prev_tag: Some("v1.0.0"),
            version_flag: Some("--version"),
        }
        .reason(&cfg),
        "aaaaaaa \"ci: a #none\" and bbbbbbb \"ci: b #none\" carry #none, and no commit since \
         v1.0.0 asks for a release"
    );
    let no_signal = decide(
        &msgs(&[("aaaaaaa", "chore: a"), ("bbbbbbb", "docs: b")]),
        &cfg,
        Some("v1.0.0"),
    );
    assert_eq!(
        NoCut::NoBump {
            decision: &no_signal,
            prev_tag: Some("v1.0.0"),
            version_flag: Some("--version"),
        }
        .reason(&cfg),
        "no release-worthy commit among 2 commits since v1.0.0, default_bump is none, and \
         Cargo.toml is not ahead of v1.0.0"
    );
}

#[test]
fn more_than_three_commits_are_counted_after_the_first_three() {
    let cfg = default_cfg();
    let d = decide(
        &msgs(&[
            ("0000000", "ci: x #none"),
            ("1111111", "fix: 1"),
            ("2222222", "fix: 2"),
            ("3333333", "fix: 3"),
            ("4444444", "fix: 4"),
            ("5555555", "fix: 5"),
        ]),
        &cfg,
        Some("v1.0.0"),
    );
    let reason = NoCut::NoBump {
        decision: &d,
        prev_tag: Some("v1.0.0"),
        version_flag: None,
    }
    .reason(&cfg);
    assert_eq!(
        reason,
        "0000000 \"ci: x #none\" carries #none, which holds back the patch release 5 commits \
         since v1.0.0 ask for (\"fix: 1\", \"fix: 2\", \"fix: 3\" and 2 more); to release, push \
         a commit carrying #patch, #minor or #major"
    );
}

#[test]
fn the_branch_and_no_change_lines_and_the_per_crate_form() {
    let cfg = default_cfg();
    let branches = vec!["main".to_string(), "release/*".to_string()];
    assert_eq!(
        NoCut::NotReleaseBranch {
            branch: "feature/x",
            release_branches: &branches,
        }
        .line(&cfg),
        "skipped tag — branch 'feature/x' is not a release branch (release_branches: main, \
         release/*)"
    );
    let unchanged = NoCut::NoChanges {
        since: Some("a-v1.0.0"),
    };
    assert_eq!(
        unchanged.line(&cfg),
        "skipped tag — no changes since a-v1.0.0"
    );
    assert_eq!(
        unchanged.crate_line(&cfg, &["a"]),
        "skipped tag for crate 'a' — no changes since a-v1.0.0"
    );
    assert_eq!(
        unchanged.crate_line(&cfg, &["a", "b"]),
        "skipped tag for crates 'a', 'b' — no changes since a-v1.0.0"
    );
}

#[test]
fn the_demotion_reads_the_version_the_bump_applies_to_and_never_a_missing_tag_as_zero() {
    let cfg = cfg_of(TagConfig {
        bump_minor_pre_major: Some(true),
        ..Default::default()
    });
    let breaking = msgs(&[("a1a1a1a", "feat!: break")]);
    let base = |tag, manifest| bump_base_major(&cfg, tag, manifest);
    assert_eq!(base(None, Some("1.2.0")), 1, "an untagged 1.x crate");
    assert_eq!(base(None, None), 0, "initial_version 0.0.0");
    assert_eq!(base(Some("v0.3.0"), Some("1.0.0")), 1, "a manifest ahead");
    assert_eq!(base(Some("v2.0.0"), Some("0.1.0")), 2, "a tag ahead");
    assert_eq!(
        decide_bump(&breaking, &cfg, base(None, Some("1.2.0"))).kind,
        BumpKind::Major
    );
    assert_eq!(
        decide_bump(&breaking, &cfg, base(Some("v0.3.0"), Some("0.3.0"))).kind,
        BumpKind::Minor
    );
}

/// A tag run that cuts nothing prints its stdout payload (`part=none`, or the
/// per-crate run's empty `anodizer-output crates=[]`) only after a
/// default-verbosity skip line built by `NoCut` (`.line(` or `.crate_line(`
/// handed to `log.status`, or the per-crate loop's `log.status(line)` over
/// those lines).
#[test]
fn no_nothing_cut_payload_in_tag_is_printed_without_a_skip_line_before_it() {
    use anodizer_core::test_helpers::test_sources::production_corpus;

    const PAYLOADS: [&str; 2] = [
        "println!(\"part=none\")",
        "println!(\"anodizer-output crates=[]\")",
    ];
    let mut seen = 0;
    let mut missing: Vec<String> = Vec::new();
    for source in production_corpus() {
        let file = source.path.to_string_lossy().replace('\\', "/");
        if !file.contains("crates/cli/src/commands/tag/") {
            continue;
        }
        for body in &source.bodies {
            let flat: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut from = 0;
            let mut hits: Vec<(usize, &str)> = PAYLOADS
                .iter()
                .flat_map(|p| flat.match_indices(p).map(|(at, _)| (at, *p)))
                .collect();
            hits.sort();
            for (at, payload) in hits {
                seen += 1;
                let before = &flat[from..at];
                let skip_line = (before.contains("log.status(&") && before.contains(".line(&"))
                    || before.contains("for line in &skipped { log.status(line); }");
                if !skip_line {
                    let name = body.lines().next().unwrap_or_default().trim().to_string();
                    missing.push(format!("{file}: {name}: {payload}"));
                }
                from = at + payload.len();
            }
        }
    }
    assert!(
        missing.is_empty(),
        "these print a nothing-cut payload with no skip line before it:\n{}",
        missing.join("\n")
    );
    // The branch guard (both dialects), no changes, no bump signal and the
    // per-crate run with nothing to tag, in its loop and `--crate` spellings.
    assert_eq!(
        seen, 6,
        "the nothing-cut payloads of tag moved or multiplied"
    );
}
