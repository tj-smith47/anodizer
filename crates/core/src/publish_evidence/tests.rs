use super::*;

#[test]
fn only_evidence_naming_something_records_published_work() {
    assert!(!PublishEvidence::new("x").records_published_work());
    let mut by_ref = PublishEvidence::new("x");
    by_ref.primary_ref = Some("r".into());
    assert!(by_ref.records_published_work());
    let mut by_path = PublishEvidence::new("x");
    by_path.artifact_paths.push(PathBuf::from("p"));
    assert!(by_path.records_published_work());
}

/// A typed list that names nothing is no work, whatever else the record
/// carries: every variant is asked with its default (empty) payload and
/// a `primary_ref` set.
#[test]
fn an_empty_typed_list_records_no_published_work() {
    use PublishEvidenceExtra as E;
    let empties = [
        E::Homebrew(Default::default()),
        E::Scoop(Default::default()),
        E::Nix(Default::default()),
        E::Winget(Default::default()),
        E::Chocolatey(Default::default()),
        E::Krew(Default::default()),
        E::Aur(Default::default()),
        E::AurSource(Default::default()),
        E::Mcp(Default::default()),
        E::Dockerhub(Default::default()),
        E::Cargo(Default::default()),
        E::Artifactory(Default::default()),
        E::Cloudsmith(Default::default()),
        E::Blob(Default::default()),
        E::Snapcraft(Default::default()),
        E::GithubRelease(Default::default()),
        E::Npm(Default::default()),
        E::GemFury(Default::default()),
        E::Iru(Default::default()),
        E::Pypi(Default::default()),
        E::Schemastore(Default::default()),
        E::HomebrewCore(Default::default()),
    ];
    for extra in empties {
        let mut e = PublishEvidence::new("x");
        e.primary_ref = Some("r".into());
        e.extra = extra;
        assert!(!e.records_published_work(), "{:?}", e.extra);
    }

    let mut blob = PublishEvidence::new("blob");
    blob.extra = E::Blob(BlobExtra {
        blob_targets: vec![BlobTargetSnapshot::default()],
    });
    assert!(blob.records_published_work());
}

/// Entries that are listed without being this run's work: a file the
/// index already held, and a snap with no uploaded revision.
#[test]
fn entries_the_run_did_not_publish_are_not_work() {
    let mut pypi = PublishEvidence::new("pypi");
    let file = |skipped_existing| PypiFileSnapshot {
        skipped_existing,
        ..Default::default()
    };
    pypi.extra = PublishEvidenceExtra::Pypi(PypiExtra {
        pypi_files: vec![file(true)],
    });
    assert!(!pypi.records_published_work());
    pypi.extra = PublishEvidenceExtra::Pypi(PypiExtra {
        pypi_files: vec![file(true), file(false)],
    });
    assert!(pypi.records_published_work());

    let mut snap = PublishEvidence::new("snapcraft");
    let entry = |revision: Option<&str>| SnapcraftTargetSnapshot {
        revision: revision.map(str::to_string),
        ..Default::default()
    };
    snap.extra = PublishEvidenceExtra::Snapcraft(SnapcraftExtra {
        snapcraft_targets: vec![entry(None)],
    });
    assert!(!snap.records_published_work());
    snap.extra = PublishEvidenceExtra::Snapcraft(SnapcraftExtra {
        snapcraft_targets: vec![entry(None), entry(Some("7"))],
    });
    assert!(snap.records_published_work());

    let mut iru = PublishEvidence::new("iru");
    let app = |mode| IruTargetSnapshot {
        mode,
        ..Default::default()
    };
    iru.extra = PublishEvidenceExtra::Iru(IruExtra {
        iru_targets: vec![app(IruMode::Existing)],
    });
    assert!(!iru.records_published_work());
    for mode in [IruMode::Created, IruMode::Updated] {
        iru.extra = PublishEvidenceExtra::Iru(IruExtra {
            iru_targets: vec![app(IruMode::Existing), app(mode)],
        });
        assert!(iru.records_published_work(), "{mode:?}");
    }
}

#[test]
fn absorb_prior_joins_same_kind_lists_once_and_leaves_other_kinds_alone() {
    let blob = |keys: &[&str]| {
        let mut e = PublishEvidence::new("blob");
        e.artifact_paths = keys.iter().map(PathBuf::from).collect();
        e.extra = PublishEvidenceExtra::Blob(BlobExtra {
            blob_targets: keys
                .iter()
                .map(|k| BlobTargetSnapshot {
                    provider: "s3".into(),
                    bucket: "b".into(),
                    key: (*k).into(),
                    ..Default::default()
                })
                .collect(),
        });
        e
    };
    let mut mine = blob(&["c", "b"]);
    assert!(mine.absorb_prior(&blob(&["a", "b"])));
    assert_eq!(mine, blob(&["c", "b", "a"]));

    // Evidence with no typed list has nothing to join, unless it is the
    // same record.
    let mut untyped = PublishEvidence::new("homebrew");
    untyped.primary_ref = Some("second".into());
    let before = untyped.clone();
    let mut earlier = PublishEvidence::new("homebrew");
    earlier.primary_ref = Some("first".into());
    assert!(!untyped.absorb_prior(&earlier));
    assert_eq!(untyped, before);
    assert!(untyped.absorb_prior(&before));
    assert_eq!(untyped, before);
    // Two different kinds never join either.
    assert!(!mine.absorb_prior(&earlier));
}

/// Two pushes to one tap are two commits: both stay, each under its own
/// sha, and the same push recorded twice stays once.
#[test]
fn absorb_prior_keeps_one_tap_entry_per_pushed_commit() {
    let tap = |commits: &[&str]| {
        let mut e = PublishEvidence::new("homebrew");
        e.extra = PublishEvidenceExtra::Homebrew(HomebrewExtra {
            homebrew_targets: commits
                .iter()
                .map(|c| HomebrewTargetSnapshot {
                    target: "app".into(),
                    repo_url: "https://github.com/o/tap.git".into(),
                    commit: Some((*c).into()),
                    ..Default::default()
                })
                .collect(),
        });
        e
    };
    let mut mine = tap(&["bbb"]);
    assert!(mine.absorb_prior(&tap(&["aaa", "bbb"])));
    assert_eq!(mine, tap(&["bbb", "aaa"]));
}

/// Whether a key existed before the release is known to the run that
/// wrote it first; a later run overwriting its own object does not make
/// the key one the release did not create, and the reverse holds too.
#[test]
fn absorb_prior_takes_overwrote_from_the_earliest_write() {
    let blob = |overwrote| {
        let mut e = PublishEvidence::new("blob");
        e.extra = PublishEvidenceExtra::Blob(BlobExtra {
            blob_targets: vec![BlobTargetSnapshot {
                provider: "s3".into(),
                bucket: "b".into(),
                key: "latest/app".into(),
                overwrote,
                ..Default::default()
            }],
        });
        e
    };
    let mut rerun = blob(true);
    assert!(rerun.absorb_prior(&blob(false)));
    assert_eq!(rerun, blob(false));

    let mut rerun = blob(false);
    assert!(rerun.absorb_prior(&blob(true)));
    assert_eq!(rerun, blob(true));
}

#[test]
fn publish_evidence_roundtrips_through_json() {
    let mut e = PublishEvidence::new("homebrew");
    e.primary_ref = Some("refs/heads/main".to_string());
    e.artifact_paths.push(PathBuf::from("dist/foo.tar.gz"));
    e.nondeterministic = Some("timestamp".to_string());
    e.extra = PublishEvidenceExtra::Homebrew(HomebrewExtra {
        homebrew_targets: vec![HomebrewTargetSnapshot {
            target: "demo".into(),
            repo_url: "https://github.com/acme/homebrew-tap.git".into(),
            branch: Some("main".into()),
            token_env_var: Some("HOMEBREW_TAP_TOKEN".into()),
            commit: None,
            pr_url: Some("https://github.com/acme/homebrew-tap/pull/4".into()),
        }],
    });

    let s = serde_json::to_string(&e).expect("serialize");
    let back: PublishEvidence = serde_json::from_str(&s).expect("deserialize");
    assert_eq!(e, back);
}

#[test]
fn cargo_extra_roundtrips_and_omits_none_registry_index() {
    let mut e = PublishEvidence::new("cargo");
    e.extra = PublishEvidenceExtra::Cargo(CargoExtra {
        cargo_yank_targets: vec![
            CargoYankTargetSnapshot {
                name: "crate-a".into(),
                version: "1.0.0".into(),
                registry: Some("my-registry".into()),
                index: None,
            },
            CargoYankTargetSnapshot {
                name: "crate-b".into(),
                version: "2.0.0".into(),
                registry: None,
                index: None,
            },
        ],
    });

    let s = serde_json::to_string(&e).expect("serialize");
    // None registry/index are omitted; the variant key is the typed shape.
    assert!(
        s.contains("cargo_yank_targets"),
        "wire carries variant key: {s}"
    );
    assert!(s.contains("my-registry"), "registry preserved: {s}");
    assert!(
        !s.contains("\"index\""),
        "None index omitted on the wire: {s}"
    );

    let back: PublishEvidence = serde_json::from_str(&s).expect("deserialize");
    assert_eq!(e, back);
    // Untagged disjointness: a Cargo payload decodes to the Cargo
    // variant, not an earlier `*_targets` variant.
    assert!(matches!(back.extra, PublishEvidenceExtra::Cargo(_)));
}

#[test]
fn artifact_digests_defaults_empty_on_v1_json_missing_the_field() {
    let v1 = r#"{
        "schema_version": 1,
        "publisher": "cargo",
        "primary_ref": null,
        "artifact_paths": [],
        "nondeterministic": null,
        "extra": null
    }"#;
    let e: PublishEvidence = serde_json::from_str(v1).expect("v1 summaries must still parse");
    assert!(e.artifact_digests.is_empty());
}

#[test]
fn artifact_digests_roundtrips_through_json() {
    let mut e = PublishEvidence::new("cargo");
    e.artifact_digests
        .insert("myapp-x86_64.tar.gz".into(), "sha256:abc123".into());
    let s = serde_json::to_string(&e).expect("serialize");
    assert!(s.contains("myapp-x86_64.tar.gz"), "{s}");
    let back: PublishEvidence = serde_json::from_str(&s).expect("deserialize");
    assert_eq!(e, back);
}

#[test]
fn publish_evidence_omits_none_fields_on_serialize() {
    let e = PublishEvidence::new("homebrew");
    let s = serde_json::to_string(&e).expect("serialize");
    assert!(
        !s.contains("primary_ref"),
        "primary_ref should be omitted when None: {s}"
    );
    assert!(
        !s.contains("nondeterministic"),
        "nondeterministic should be omitted when None: {s}"
    );
    let back: PublishEvidence = serde_json::from_str(&s).expect("deserialize");
    assert_eq!(e, back);
}

#[test]
fn publish_evidence_rejects_unknown_fields() {
    let bad = r#"{
        "schema_version": 1,
        "publisher": "homebrew",
        "primary_ref": null,
        "artifact_paths": [],
        "nondeterministic": null,
        "extra": null,
        "future_field": "boom"
    }"#;
    let r: Result<PublishEvidence, _> = serde_json::from_str(bad);
    assert!(r.is_err(), "deny_unknown_fields should reject future_field");
}

#[test]
fn empty_variant_serializes_as_null() {
    // The Empty variant is the default for newly constructed evidence;
    // testing its wire shape ensures back-compat with the prior `{}` /
    // null default and avoids accidental shape drift.
    let e = PublishEvidence::new("homebrew");
    let s = serde_json::to_string(&e).expect("serialize");
    let v: serde_json::Value = serde_json::from_str(&s).expect("parse");
    assert_eq!(v["extra"], serde_json::Value::Null);
}

#[test]
fn empty_variant_deserializes_from_null() {
    // Untagged enum: null reaches Empty (the unit variant is the
    // only one that accepts a null payload). Check the wire shape
    // so a future variant addition that breaks this path fails
    // here.
    let from_null = serde_json::from_str::<PublishEvidenceExtra>("null").expect("null");
    assert_eq!(from_null, PublishEvidenceExtra::Empty);
}

#[test]
fn krew_extra_roundtrips_pr_direct_targets() {
    // The PrDirect flow records one `KrewTargetSnapshot` per crate
    // whose publish opened a krew-index PR; the BotWebhook flow
    // records none. Check the round-trip so the rollback consumer
    // always reads back the coordinates it needs to close the PR.
    let extra = KrewExtra {
        krew_targets: vec![KrewTargetSnapshot {
            target: "mytool".into(),
            upstream_owner: "kubernetes-sigs".into(),
            upstream_repo: "krew-index".into(),
            fork_owner: "acme".into(),
            branch: "mytool-v1.2.3".into(),
            token_env_var: Some("KREW_INDEX_TOKEN".into()),
            pr_url: None,
        }],
    };
    let json = serde_json::to_string(&extra).expect("serialize");
    let back: KrewExtra = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, extra);
}

#[test]
fn iru_extra_roundtrips_and_refuses_an_unknown_field() {
    let extra = IruExtra {
        iru_targets: vec![IruTargetSnapshot {
            target: "MyApp 1.4.0 (0f3c)".into(),
            url: "https://acme.api.kandji.io".into(),
            url_carries_secret: false,
            library_item_id: "0f3c".into(),
            name: "MyApp 1.4.0".into(),
            artifact: "myapp-1.4.0.pkg".into(),
            sha256: "ab".repeat(32),
            mode: IruMode::Updated,
            previous_file_key: Some("companies/x/library/custom_apps/old.pkg".into()),
            previous_name: Some("MyApp 1.3.0".into()),
            api_token_env_var: "IRU_API_TOKEN".into(),
        }],
    };
    let json = serde_json::to_string(&extra).expect("serialize");
    assert!(json.contains(r#""mode":"updated""#), "{json}");
    let back: IruExtra = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, extra);

    let created = IruTargetSnapshot::default();
    let json = serde_json::to_string(&created).expect("serialize");
    assert!(!json.contains("previous_"), "{json}");

    let unknown = json.replacen('{', r#"{"api_token":"secret","#, 1);
    assert!(serde_json::from_str::<IruTargetSnapshot>(&unknown).is_err());
}

#[test]
fn krew_extra_empty_targets_serializes() {
    // The BotWebhook flow records no targets — an empty `KrewExtra`
    // must still round-trip cleanly.
    let extra = KrewExtra {
        krew_targets: vec![],
    };
    let json = serde_json::to_string(&extra).expect("serialize");
    let back: KrewExtra = serde_json::from_str(&json).expect("deserialize");
    assert!(back.krew_targets.is_empty());
}

#[test]
fn krew_extra_tolerates_orphan_bot_template_key() {
    // A `report.json` written by an intra-branch build that still
    // carried the since-removed `bot_template_pre_image_shas` field
    // must still deserialize for rollback — the orphan key is ignored.
    let blob = r#"{
        "krew_targets": [{
            "target": "mytool",
            "upstream_owner": "kubernetes-sigs",
            "upstream_repo": "krew-index",
            "fork_owner": "acme",
            "branch": "mytool-v1.2.3"
        }],
        "bot_template_pre_image_shas": {"plugins/mytool.yaml": "deadbeef"}
    }"#;
    let back: KrewExtra = serde_json::from_str(blob).expect("orphan key must be tolerated");
    assert_eq!(back.krew_targets.len(), 1);
    assert_eq!(back.krew_targets[0].target, "mytool");

    // The same blob must deserialize through the full untagged
    // `PublishEvidenceExtra` dispatch (the path rollback actually
    // takes), ending up in the Krew variant.
    let via_enum: PublishEvidenceExtra =
        serde_json::from_str(blob).expect("untagged dispatch must tolerate orphan key");
    assert!(matches!(via_enum, PublishEvidenceExtra::Krew(_)));
}

/// A report from a release that wrote the bump's variable as
/// `token_env_var` decodes to that source, keeps it when written again,
/// and merges with a new record of the same bump into one target.
#[test]
fn a_homebrew_core_token_env_var_decodes_as_the_token_source() {
    let old = r#"{"schema_version":2,"publisher":"homebrew-core","artifact_paths":[],
        "extra":{"homebrew_core_targets":[{"formula":"my-tool","version":"1.2.3",
        "upstream_owner":"Homebrew","upstream_repo":"homebrew-core","head_owner":"forkuser",
        "branch":"bump-my-tool-1.2.3","direct_commit":false,
        "pr_url":"https://github.com/Homebrew/homebrew-core/pull/1",
        "token_env_var":"COMMITTER_TOKEN"}]}}"#;
    let source = |e: &PublishEvidence| match &e.extra {
        PublishEvidenceExtra::HomebrewCore(x) => x
            .homebrew_core_targets
            .iter()
            .map(|t| t.token_source.clone())
            .collect::<Vec<_>>(),
        other => panic!("decoded as {other:?}"),
    };
    let decoded: PublishEvidence = serde_json::from_str(old).expect("old report decodes");
    let want = Some(TokenSource::EnvVar("COMMITTER_TOKEN".into()));
    assert_eq!(source(&decoded), vec![want.clone()]);

    let rewritten = serde_json::to_string(&decoded).expect("serialize");
    assert!(
        rewritten.contains(r#""token_env_var":"COMMITTER_TOKEN""#),
        "{rewritten}"
    );
    assert!(!rewritten.contains("token_source"), "{rewritten}");
    let again: PublishEvidence = serde_json::from_str(&rewritten).expect("decode");
    assert_eq!(source(&again), vec![want.clone()]);

    let mut current = decoded.clone();
    let PublishEvidenceExtra::HomebrewCore(x) = &mut current.extra else {
        unreachable!()
    };
    x.homebrew_core_targets[0].token_source = want.clone();
    current.primary_ref = Some("new run".into());
    assert!(current.absorb_prior(&decoded));
    assert_eq!(source(&current), vec![want]);

    let mut field = decoded;
    let PublishEvidenceExtra::HomebrewCore(x) = &mut field.extra else {
        unreachable!()
    };
    x.homebrew_core_targets[0].token_source = Some(TokenSource::RepositoryField);
    let json = serde_json::to_string(&field).expect("serialize");
    assert!(
        json.contains(r#""token_env_var":"repository.token""#) && !json.contains("token_source"),
        "{json}"
    );
    let back: PublishEvidence = serde_json::from_str(&json).expect("decode");
    assert_eq!(back, field);
}

/// Every report this build writes for a homebrew-core bump decodes with
/// the target struct of 0.28.1, copied here as it shipped
/// (`deny_unknown_fields`, no `token_source`), and decodes back to the
/// same source with this build's struct.
#[test]
fn a_homebrew_core_report_from_this_build_decodes_in_0_28_1() {
    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct HomebrewCoreTargetSnapshotV0281 {
        formula: String,
        version: String,
        upstream_owner: String,
        upstream_repo: String,
        head_owner: String,
        branch: String,
        direct_commit: bool,
        #[serde(default)]
        pr_url: Option<String>,
        #[serde(default)]
        token_env_var: Option<String>,
    }
    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct HomebrewCoreExtraV0281 {
        homebrew_core_targets: Vec<HomebrewCoreTargetSnapshotV0281>,
    }

    for source in [
        None,
        Some(TokenSource::EnvVar("COMMITTER_TOKEN".into())),
        Some(TokenSource::PullRequestField),
        Some(TokenSource::RepositoryField),
        Some(TokenSource::RunToken),
    ] {
        let extra = HomebrewCoreExtra {
            homebrew_core_targets: vec![HomebrewCoreTargetSnapshot {
                formula: "my-tool".into(),
                version: "1.2.3".into(),
                upstream_owner: "Homebrew".into(),
                upstream_repo: "homebrew-core".into(),
                head_owner: "forkuser".into(),
                branch: "bump-my-tool-1.2.3".into(),
                direct_commit: false,
                pr_url: Some("https://github.com/Homebrew/homebrew-core/pull/1".into()),
                token_source: source.clone(),
                direct_commit_file: None,
            }],
        };
        let json = serde_json::to_string(&extra).expect("serialize");
        let old: HomebrewCoreExtraV0281 = serde_json::from_str(&json)
            .unwrap_or_else(|e| panic!("0.28.1 refuses {source:?}: {e}: {json}"));
        assert_eq!(old.homebrew_core_targets.len(), 1);
        let back: HomebrewCoreExtra = serde_json::from_str(&json).expect("decode");
        assert_eq!(back, extra, "{json}");
    }
}

#[test]
fn publish_evidence_schema_version_is_two() {
    // The constant is the operator-visible signal for the evidence
    // wire format. A future bump must update this test alongside
    // the constant.
    assert_eq!(PublishEvidence::CURRENT_SCHEMA_VERSION, 2);
}

#[test]
fn publish_evidence_extra_json_shape_matches_pre_typed_form() {
    // Wire-format test: downstream consumers of
    // `dist/run-<id>/report.json` see the same byte shape that
    // shipped pre-typed-enum. A variant addition that drifts the
    // shape (e.g. wraps the homebrew_targets array in an extra
    // object) fails this test.
    let e = PublishEvidence {
        extra: PublishEvidenceExtra::Homebrew(HomebrewExtra {
            homebrew_targets: vec![HomebrewTargetSnapshot {
                target: "demo".into(),
                repo_url: "https://github.com/owner/tap".into(),
                branch: Some("anodizer-update".into()),
                token_env_var: Some("ANODIZER_GITHUB_TOKEN".into()),
                commit: None,
                pr_url: None,
            }],
        }),
        ..PublishEvidence::new("homebrew")
    };
    let s = serde_json::to_string(&e).expect("serialize");
    let v: serde_json::Value = serde_json::from_str(&s).expect("parse");
    let t = &v["extra"]["homebrew_targets"][0];
    assert_eq!(t["target"], "demo");
    assert_eq!(t["repo_url"], "https://github.com/owner/tap");
    assert_eq!(t["branch"], "anodizer-update");
    assert_eq!(t["token_env_var"], "ANODIZER_GITHUB_TOKEN");
    // Defense-in-depth: no credential-shaped keys in the rendered
    // form (matches the per-publisher `*_extra_carries_no_secret_material`
    // tests but tested at the core wire-format level).
    assert!(!s.contains("\"token\":"), "{s}");
    assert!(!s.contains("\"password\":"), "{s}");
    assert!(!s.contains("\"pat\":"), "{s}");
    assert!(!s.contains("\"private_key\":"), "{s}");
    assert!(!s.contains("\"secret\":"), "{s}");
    assert!(!s.contains("\"api_key\":"), "{s}");
}

/// One record whose URL field may hold a template: the snapshot type, the
/// field, its `*_carries_secret` flag, and the names production code reads
/// a list of them under (type aliases and the `*Extra` field).
#[derive(Debug)]
struct RecordedUrl {
    snapshot: String,
    field: String,
    flag: String,
    names: Vec<String>,
}

/// The text from `open` (just past an opening bracket) to its matching close.
fn bracket_body(text: &str, open: usize) -> &str {
    let literals = crate::test_helpers::test_sources::literal_spans(text);
    let mut depth = 1usize;
    let mut i = open;
    while i < text.len() {
        if let Some(r) = literals.iter().find(|r| r.start == i) {
            i = r.end;
            continue;
        }
        match text.as_bytes()[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &text[open..i];
                }
            }
            _ => {}
        }
        i += 1;
    }
    &text[open..]
}

/// Every snapshot in `evidence_sources` that carries a `*_carries_secret`
/// flag, with the field its accessor renders through `render_recorded_url`,
/// and the names `aliases_in` gives it.
fn recorded_urls(evidence_sources: &[&str], aliases_in: &[&str]) -> Vec<RecordedUrl> {
    use crate::test_helpers::test_sources::cached_regex;
    let structure = cached_regex(r"pub struct (\w+Snapshot) \{");
    let flag = cached_regex(r"pub (\w+_carries_secret): bool");
    let list = cached_regex(r"pub (\w+): Vec<(\w+Snapshot)>");
    let mut found = Vec::new();
    for text in evidence_sources {
        for c in structure.captures_iter(text) {
            let fields = bracket_body(text, c.get(0).expect("whole").end());
            let Some(f) = flag.captures(fields) else {
                continue;
            };
            let snapshot = c[1].to_string();
            let accessor = cached_regex(format!(
                r"render_recorded_url\(\s*&?self\.(\w+)(?:\.as_str\(\))?,\s*self\.{flag}\b|self\.(\w+)\.as_deref\(\)\.map\(\|(\w+)\|\s*\{{?\s*crate::template::render_recorded_url\(\s*(\w+),\s*self\.{flag}\b",
                flag = &f[1]
            ));
            let c = accessor.captures(text).unwrap_or_else(|| {
                panic!("{snapshot} renders its URL through render_recorded_url")
            });
            let field = c
                .get(1)
                .or_else(|| c.get(2))
                .expect("a field")
                .as_str()
                .to_string();
            let mut names = vec![snapshot.clone()];
            names.extend(
                list.captures_iter(text)
                    .filter(|l| l[2] == snapshot)
                    .map(|l| l[1].to_string()),
            );
            let alias = cached_regex(format!(r"type (\w+) = [\w:]*\b{snapshot};"));
            for source in aliases_in {
                names.extend(alias.captures_iter(source).map(|a| a[1].to_string()));
            }
            // A function that hands out a list of the records (a decoder of
            // the evidence's extra) names them too, so a body reading the
            // list through it is read.
            let mut decoders = Vec::new();
            for name in &names {
                let decoder = cached_regex(format!(
                    r"fn (\w+)\s*(?:<[^>]*>)?\([^)]*\)\s*->\s*Vec<[\w:]*\b{name}>"
                ));
                for source in aliases_in {
                    decoders.extend(decoder.captures_iter(source).map(|d| d[1].to_string()));
                }
            }
            names.extend(decoders);
            names.sort();
            names.dedup();
            found.push(RecordedUrl {
                snapshot,
                field,
                flag: f[1].to_string(),
                names,
            });
        }
    }
    found.sort_by(|a, b| a.snapshot.cmp(&b.snapshot));
    found
}

/// The ways `bodies` handle a recorded URL other than through its
/// snapshot's accessor: a read of the `*_carries_secret` flag, the field
/// (or a `let` bound to it) handed to a template renderer or to
/// `RenderedUrl::new` / `RenderedUrl::rendered`, or the field copied into
/// a `…Config { … }` literal (a config a store or client builder would
/// render). A body is read
/// when it names a snapshot, an alias of one, its list field or a function
/// returning a list of them; a config field of the same name
/// (`config.endpoint`, `cfg.url`) is no record. A record read through an
/// index or a call (`targets[0].endpoint`, `targets.first().unwrap().url`)
/// is a read. Every body is also read for a value taken from
/// `artifact_paths`, which holds a second copy of each recorded upload
/// target: a `for` or `let` binding of it, followed through later `let`s,
/// handed to a renderer is reported.
fn recorded_url_misuses(records: &[RecordedUrl], bodies: &[String]) -> Vec<String> {
    use crate::test_helpers::test_sources::{cached_regex, without_comments};
    let renderer = cached_regex(
        r"\b(?:render_url|render_url_with|render_template|render_with_vars|render_secret|render|RenderedUrl::new|RenderedUrl::rendered)\s*\(",
    );
    let mut found = Vec::new();
    for body in bodies {
        let body = without_comments(body);
        let head = body.lines().next().unwrap_or_default().trim().to_string();
        let mut tainted: Vec<String> =
            cached_regex(r"\bfor\s+(\w+)\s+in\s+[^{]*\bartifact_paths\b")
                .captures_iter(&body)
                .map(|c| c[1].to_string())
                .collect();
        let lets: Vec<(String, String)> = cached_regex(r"\blet\s+(\w+)\s*(?::[^=]*)?=([^;]*);")
            .captures_iter(&body)
            .map(|c| (c[1].to_string(), c[2].to_string()))
            .collect();
        loop {
            let before = tainted.len();
            for (name, value) in &lets {
                let reads = value.contains("artifact_paths")
                    || tainted
                        .iter()
                        .any(|t| cached_regex(format!(r"\b{t}\b")).is_match(value));
                if reads && !tainted.contains(name) {
                    tainted.push(name.clone());
                }
            }
            if tainted.len() == before {
                break;
            }
        }
        for m in renderer.find_iter(&body) {
            let first = bracket_body(&body, m.end())
                .split(',')
                .next()
                .unwrap_or_default();
            if first.contains("artifact_paths")
                || tainted
                    .iter()
                    .any(|t| cached_regex(format!(r"^\s*&?\s*{t}\b")).is_match(first))
            {
                found.push(format!("{head} renders a recorded artifact path"));
            }
        }
        for record in records {
            let named = record
                .names
                .iter()
                .any(|n| cached_regex(format!(r"\b{n}\b")).is_match(&body));
            if !named {
                continue;
            }
            let flag_read = cached_regex(format!(r"\.{}\b(\s*:)?", record.flag));
            if flag_read.captures_iter(&body).any(|c| c.get(1).is_none()) {
                found.push(format!("{head} reads {}", record.flag));
            }
            let field = &record.field;
            let read =
                format!(r"\b(\w+)(?:\s*\[[^\]]*\]|\s*\.\s*\w+\s*\([^()]*\))*\s*\.\s*{field}\b");
            let record_read = |text: &str| {
                cached_regex(&read).captures_iter(text).any(|c| {
                    !c[1].to_ascii_lowercase().contains("cfg")
                        && !c[1].to_ascii_lowercase().contains("config")
                })
            };
            let bound: Vec<String> = cached_regex(r"\blet\s+(\w+)\s*(?::[^=]*)?=([^;]*);")
                .captures_iter(&body)
                .filter(|c| record_read(&c[2]))
                .map(|c| c[1].to_string())
                .collect();
            for m in renderer.find_iter(&body) {
                let args = bracket_body(&body, m.end());
                let first = args.split(',').next().unwrap_or_default();
                let via_binding = bound
                    .iter()
                    .any(|b| cached_regex(format!(r"^\s*&?\s*{b}\b")).is_match(first));
                if record_read(first) || via_binding {
                    found.push(format!("{head} renders {field} of {}", record.snapshot));
                }
            }
            let copied = cached_regex(format!(r"\b{field}\s*:\s*&?\s*(\w+)\s*\.\s*{field}\b"));
            let config_literal = cached_regex(r"\b\w*Config\s*\{");
            let copies = config_literal.find_iter(&body).any(|m| {
                copied.captures_iter(bracket_body(&body, m.end())).any(|c| {
                    !c[1].to_ascii_lowercase().contains("cfg")
                        && !c[1].to_ascii_lowercase().contains("config")
                })
            });
            if copies {
                found.push(format!("{head} copies {field} of {}", record.snapshot));
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// A recorded URL is rendered again only through its snapshot's accessor,
/// which goes through `render_recorded_url` and refuses a template whose
/// variable is unset, so a rollback or a landing probe never sends a
/// request to a URL rendered with an empty value. Every record with a
/// `*_carries_secret` flag joins the population.
#[test]
fn every_recorded_url_is_rendered_through_render_recorded_url() {
    use crate::test_helpers::test_sources::production_corpus;
    let corpus = production_corpus();
    let evidence: Vec<&str> = corpus
        .iter()
        .filter(|s| {
            s.path
                .to_string_lossy()
                .replace('\\', "/")
                .contains("crates/core/src/publish_evidence")
        })
        .map(|s| s.text.as_str())
        .collect();
    let all: Vec<&str> = corpus.iter().map(|s| s.text.as_str()).collect();
    let records = recorded_urls(&evidence, &all);
    let summary: Vec<(String, String)> = records
        .iter()
        .map(|r| (r.snapshot.clone(), r.field.clone()))
        .collect();
    assert_eq!(
        summary,
        [
            ("ArtifactoryTargetSnapshot", "url"),
            ("BlobTargetSnapshot", "endpoint"),
            ("IruTargetSnapshot", "url"),
            ("McpTargetSnapshot", "registry_url"),
            ("NpmTargetSnapshot", "registry"),
            ("PypiFileSnapshot", "repository"),
        ]
        .map(|(a, b)| (a.to_string(), b.to_string()))
    );
    let artifactory = records
        .iter()
        .find(|r| r.snapshot == "ArtifactoryTargetSnapshot")
        .expect("the artifactory record");
    assert!(
        artifactory
            .names
            .iter()
            .any(|n| n == "decode_artifactory_targets"),
        "{:?}",
        artifactory.names
    );
    let outside: Vec<String> = corpus
        .iter()
        .filter(|s| {
            !s.path
                .to_string_lossy()
                .replace('\\', "/")
                .contains("crates/core/src/publish_evidence")
        })
        .flat_map(|s| s.bodies.iter().cloned())
        .collect();
    assert_eq!(
        recorded_url_misuses(&records, &outside),
        Vec::<String>::new()
    );
}

/// The misuse scan in both directions: a flag read, a recorded field handed
/// to a renderer directly, through a `let`, through an index or through a
/// list a decoder returned, wrapped in `RenderedUrl::new`, or copied into a
/// config, and an `artifact_paths` entry handed to a renderer, are reported;
/// the accessor, a config field of the same name, a struct literal writing
/// the flag, an `artifact_paths` entry resolved through `recorded_url` and a
/// body naming no record pass.
#[test]
fn a_recorded_url_rendered_outside_its_accessor_is_reported_in_every_spelling() {
    let records = vec![RecordedUrl {
        snapshot: "BlobTargetSnapshot".into(),
        field: "endpoint".into(),
        flag: "endpoint_carries_secret".into(),
        names: vec![
            "BlobTargetSnapshot".into(),
            "BlobTarget".into(),
            "blob_targets".into(),
            "decode_blob_targets".into(),
        ],
    }];
    let bodies = [
        "fn flag(t: &BlobTarget) {\n    let shown = RenderedUrl::display_recorded(e, t.endpoint_carries_secret);\n}",
        "fn direct(t: &BlobTarget, ctx: &Context) {\n    let url = ctx.render_url(t.endpoint.as_deref().unwrap())?;\n}",
        "fn bound(t: &BlobTarget, ctx: &Context) {\n    let ep = t.endpoint.as_deref();\n    let url = ep.map(|e| ctx.render_url(e));\n    let u = ctx.render_url(ep.unwrap())?;\n}",
        "fn wrapped(t: &BlobTarget) {\n    let u = RenderedUrl::new(t.endpoint.clone().unwrap(), true);\n}",
        "fn copied(t: &BlobTarget) {\n    let cfg = BlobConfig {\n        endpoint: t.endpoint.clone(),\n        ..Default::default()\n    };\n}",
        "fn accessor(t: &BlobTarget, ctx: &Context) {\n    let url = t.endpoint_url(ctx.template_vars());\n    let shown = t.shown_endpoint();\n}",
        "fn config(blob_cfg: &BlobConfig, t: &BlobTarget, ctx: &Context) {\n    let url = ctx.render_url(blob_cfg.endpoint.as_deref().unwrap())?;\n}",
        "fn written(url: &RenderedUrl) -> BlobTargetSnapshot {\n    BlobTargetSnapshot { endpoint: None, endpoint_carries_secret: url.carries_secret() }\n}",
        "fn unrelated(c: &Other, ctx: &Context) {\n    let url = ctx.render_url(&c.endpoint)?;\n}",
        "fn recorded(t: Pushed) -> BlobTarget {\n    BlobTarget { endpoint: t.endpoint.recorded(), endpoint_carries_secret: t.endpoint.carries_secret() }\n}",
        "fn indexed(group_targets: &[BlobTarget], ctx: &Context) {\n    let url = ctx.render_url(group_targets[0].endpoint.as_deref().unwrap())?;\n}",
        "fn first(ctx: &Context, e: &PublishEvidence) {\n    let structured = decode_blob_targets(&e.extra);\n    let url = structured.first().map(|t| ctx.render_url(&t.endpoint));\n}",
        "fn paths(ctx: &Context, evidence: &PublishEvidence) {\n    for p in &evidence.artifact_paths {\n        let url = p.display().to_string();\n        let rendered = ctx.render_url(&url)?;\n    }\n}",
        "fn path_kept(ctx: &Context, evidence: &PublishEvidence) {\n    for p in &evidence.artifact_paths {\n        let url = p.display().to_string();\n        let rendered = recorded_url(&structured, &url, ctx.template_vars())?;\n    }\n}",
    ]
    .map(str::to_string);
    assert_eq!(
        recorded_url_misuses(&records, &bodies),
        vec![
            "fn bound(t: &BlobTarget, ctx: &Context) { renders endpoint of BlobTargetSnapshot",
            "fn copied(t: &BlobTarget) { copies endpoint of BlobTargetSnapshot",
            "fn direct(t: &BlobTarget, ctx: &Context) { renders endpoint of BlobTargetSnapshot",
            "fn first(ctx: &Context, e: &PublishEvidence) { renders endpoint of BlobTargetSnapshot",
            "fn flag(t: &BlobTarget) { reads endpoint_carries_secret",
            "fn indexed(group_targets: &[BlobTarget], ctx: &Context) { renders endpoint of BlobTargetSnapshot",
            "fn paths(ctx: &Context, evidence: &PublishEvidence) { renders a recorded artifact path",
            "fn wrapped(t: &BlobTarget) { renders endpoint of BlobTargetSnapshot",
        ]
    );
}
