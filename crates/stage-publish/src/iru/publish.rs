//! Publish flow of the `iru:` block: resolve and check the config, select
//! the macOS artifacts, then per artifact upload the file and create or
//! update the Custom App.

use std::path::PathBuf;

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{IruConfig, IruInstallEnforcement, IruInstallType, validate_iru};
use anodizer_core::context::Context;
use anodizer_core::entry_gate::GateVerdict;
use anodizer_core::http::RenderedUrl;
use anodizer_core::log::StageLogger;
use anodizer_core::publish_evidence::{IruMode, IruTargetSnapshot};
use anyhow::{Context as _, Result, anyhow, bail};

use super::api::{CustomApp, IruApi};
use crate::publisher_helpers::count_noun;

/// The variable the API token is read from when `iru.api_token` is unset.
pub(crate) const TOKEN_ENV: &str = "IRU_API_TOKEN";

/// The config field the token is read from first, and the label it renders
/// under.
pub(crate) const TOKEN_FIELD: &str = "iru.api_token";

/// The artifact kinds a Custom App can carry.
pub(crate) const KINDS: [ArtifactKind; 5] = [
    ArtifactKind::Archive,
    ArtifactKind::UploadableBinary,
    ArtifactKind::UniversalBinary,
    ArtifactKind::DiskImage,
    ArtifactKind::MacOsPackage,
];

/// The `iru:` block with its templates rendered and its token resolved.
pub(crate) struct Resolved {
    /// API base URL, without a trailing `/`.
    pub url: RenderedUrl,
    /// The API token.
    pub token: String,
    /// Where the token came from: `iru.api_token` or `IRU_API_TOKEN`.
    pub token_source: &'static str,
    /// The library item to update; `None` creates one per artifact.
    pub library_item_id: Option<String>,
    /// The rendered `self_service_category_id`, when set.
    pub category: Option<String>,
}

/// Why the publisher has nothing to do.
pub(crate) struct Skip {
    /// The outcome recorded for the run summary.
    pub reason: anodizer_core::SkipReason,
    /// The status line printed.
    pub message: String,
}

/// One artifact this run sends to Iru.
#[derive(Clone)]
pub(crate) struct Job {
    /// File on disk.
    pub path: PathBuf,
    /// File name, sent to Iru as the upload name.
    pub file: String,
    /// The rendered Custom App name.
    pub name: String,
    /// The install type sent: the configured one, else on create the one
    /// the extension names; `None` on an update that leaves it unset.
    pub install_type: Option<IruInstallType>,
}

/// Resolve the token: `iru.api_token` rendered, then `IRU_API_TOKEN`.
/// Returns the token and where it came from, or `None` when neither is set.
pub(crate) fn resolve_token(
    ctx: &Context,
    cfg: &IruConfig,
) -> Result<Option<(String, &'static str)>> {
    Ok(ctx
        .config_or_env_secret_from(TOKEN_FIELD, cfg.api_token.as_deref(), &[TOKEN_ENV])?
        .map(|(token, source)| match source {
            anodizer_core::context::SecretSource::Config => (token, TOKEN_FIELD),
            anodizer_core::context::SecretSource::Env(name) => (token, name),
        }))
}

/// The rendered `url`, without surrounding space or a trailing `/`.
pub(crate) fn api_url(ctx: &Context, cfg: &IruConfig) -> Result<RenderedUrl> {
    let rendered = ctx
        .render_url(cfg.url.as_deref().unwrap_or(""))
        .context("could not apply templates")?;
    let url = rendered.map(|u| u.trim().trim_end_matches('/').to_string());
    if url.as_str().is_empty() {
        bail!("url templated to an empty string");
    }
    Ok(url)
}

/// The rendered `library_item_id`, `None` when it is unset or empty. A
/// template that renders empty is an error.
pub(crate) fn library_item_id(ctx: &Context, cfg: &IruConfig) -> Result<Option<String>> {
    let Some(raw) = cfg.library_item_id.as_deref().filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let id = ctx
        .render_template(raw)
        .context("could not apply templates")?;
    if id.trim().is_empty() {
        bail!("library_item_id templated to an empty string");
    }
    Ok(Some(id.trim().to_string()))
}

/// Evaluate `skip` and `if`, in that order. `Some` when the block is off.
pub(crate) fn gate(ctx: &Context, cfg: &IruConfig) -> Result<Option<Skip>> {
    if cfg.url.as_deref().unwrap_or("").trim().is_empty() {
        return Ok(Some(Skip {
            reason: anodizer_core::SkipReason::NotConfigured,
            message: "skipped iru — iru.url is not set".to_string(),
        }));
    }
    let gate = entry_gate(ctx, cfg).context("could not evaluate iru.skip and iru.if")?;
    if gate.is_active() {
        return Ok(None);
    }
    let message = match gate {
        anodizer_core::entry_gate::EntryGate::Run(GateVerdict::Skip) => {
            "skipped iru — iru.skip is set".to_string()
        }
        anodizer_core::entry_gate::EntryGate::Run(_) => {
            "skipped iru — `if` condition evaluated falsy".to_string()
        }
        crates => crates.skip_lines(ctx, "iru", cfg.ids.as_deref()).join("; "),
    };
    Ok(Some(Skip {
        reason: anodizer_core::SkipReason::NotApplicable,
        message,
    }))
}

/// The `iru:` block's `skip` and `if` gates, read under each crate whose
/// artifacts it can upload by the reader the plan uses
/// ([`anodizer_core::entry_gate::top_level_entry_gate`]).
pub(crate) fn entry_gate(
    ctx: &Context,
    cfg: &IruConfig,
) -> Result<anodizer_core::entry_gate::EntryGate> {
    anodizer_core::entry_gate::top_level_entry_gate(
        ctx,
        cfg.ids.as_deref(),
        cfg.skip.as_ref(),
        None,
        cfg.if_condition.as_deref(),
        None,
    )
}

/// Render `url`, `api_token`, `library_item_id` and
/// `self_service_category_id`, resolve the token and check the field rules.
pub(crate) fn resolve(ctx: &Context, cfg: &IruConfig) -> Result<Resolved> {
    let url = api_url(ctx, cfg)?;
    let token = resolve_token(ctx, cfg).context("could not apply templates")?;
    let library_item_id = library_item_id(ctx, cfg)?;
    let category = cfg
        .self_service_category_id
        .as_deref()
        .map(|raw| {
            ctx.render_template(raw)
                .context("could not apply templates")
        })
        .transpose()?;
    // A dry run sends nothing, so it runs without the token.
    let (token, token_source) = match token {
        Some(found) => found,
        None if ctx.is_dry_run() => (String::new(), TOKEN_ENV),
        None => {
            bail!("missing API token: set iru.api_token or the ${TOKEN_ENV} environment variable")
        }
    };
    let creating = library_item_id.is_none();
    let mut checked = cfg.clone();
    checked.self_service_category_id = category.clone();
    validate_iru(&checked, creating, cfg.install_type).map_err(|e| anyhow!(e))?;
    Ok(Resolved {
        url,
        token,
        token_source,
        library_item_id,
        category,
    })
}

/// What an `iru:` block that updates one library item packs: the run's
/// Custom App kinds built for macOS.
pub const PACKS: anodizer_core::crate_scope::EntryPacks = anodizer_core::crate_scope::EntryPacks {
    artifact: |a| KINDS.contains(&a.kind) && a.goos().as_deref() == Some("darwin"),
    output: anodizer_core::crate_scope::PackedOutput::MacosDownloads,
};

/// The crate the `iru:` block belongs to: the crate whose macOS downloads it
/// uploads ([`anodizer_core::crate_scope::packing_entry_owner`] over
/// [`PACKS`]).
pub(crate) fn entry_owner(ctx: &Context, cfg: &IruConfig) -> String {
    anodizer_core::crate_scope::packing_entry_owner(ctx, cfg.ids.as_deref(), &PACKS)
}

/// The artifacts the block selects: Custom App kinds, filtered by `ids`,
/// built for macOS. `Err` carries the skip when none is left.
pub(crate) fn select(ctx: &Context, cfg: &IruConfig) -> std::result::Result<Vec<Artifact>, Skip> {
    // A crate the gate turns off keeps its artifacts out; a gate that does
    // not render was reported by `gate` before this runs.
    let gate = entry_gate(ctx, cfg).ok();
    let matched: Vec<&Artifact> = ctx
        .artifacts
        .all()
        .iter()
        .filter(|a| KINDS.contains(&a.kind))
        .filter(|a| anodizer_core::artifact::matches_id_filter(a, cfg.ids.as_deref()))
        .filter(|a| gate.as_ref().is_none_or(|g| g.admits(ctx, &a.crate_name)))
        .collect();
    if matched.is_empty() {
        return Err(Skip {
            reason: anodizer_core::SkipReason::NotApplicable,
            message: "skipped iru — no artifacts found matching the given filters".to_string(),
        });
    }
    let darwin: Vec<Artifact> = matched
        .into_iter()
        .filter(|a| a.goos().as_deref() == Some("darwin"))
        .cloned()
        .collect();
    if darwin.is_empty() {
        return Err(Skip {
            reason: anodizer_core::SkipReason::NotApplicable,
            message: "skipped iru — no macOS artifacts found matching the given filters"
                .to_string(),
        });
    }
    Ok(darwin)
}

/// Check that each artifact is a file its install type accepts, and that
/// the field rules hold for a type derived from the extension.
pub(crate) fn check_artifacts(
    cfg: &IruConfig,
    resolved: &Resolved,
    artifacts: &[Artifact],
) -> Result<Vec<Option<IruInstallType>>> {
    let creating = resolved.library_item_id.is_none();
    let mut types = Vec::with_capacity(artifacts.len());
    for a in artifacts {
        let found = IruInstallType::from_file_name(a.name());
        let install_type = match cfg.install_type {
            Some(t) => {
                if found != Some(t) {
                    bail!(
                        "artifact {:?} is not compatible with install_type {t}: use iru.ids to select only {} artifacts",
                        a.name(),
                        t.extension()
                    );
                }
                Some(t)
            }
            None => {
                let Some(t) = found else {
                    bail!(
                        "artifact {:?} is not a Custom App file: use iru.ids to select only .dmg, .pkg, .zip artifacts",
                        a.name()
                    );
                };
                if creating {
                    let mut checked = cfg.clone();
                    checked.self_service_category_id = resolved.category.clone();
                    validate_iru(&checked, true, Some(t)).map_err(|e| anyhow!(e))?;
                    Some(t)
                } else {
                    None
                }
            }
        };
        types.push(install_type);
    }
    Ok(types)
}

/// Render the Custom App name of one artifact in the current scope.
fn render_name(ctx: &Context, cfg: &IruConfig, a: &Artifact) -> Result<String> {
    let mut vars = ctx.template_vars().clone();
    vars.set("ArtifactName", a.name());
    vars.set("ArtifactExt", &a.ext());
    if let Some(id) = a.metadata.get("id") {
        vars.set("ArtifactID", id);
    }
    anodizer_core::archive_name::seed_artifact_target_vars(
        &mut vars,
        a.target.as_deref(),
        a.metadata.get("amd64_variant").map(String::as_str),
    );
    let raw = cfg
        .name
        .as_deref()
        .filter(|n| !n.is_empty())
        .unwrap_or("{{ ProjectName }}");
    anodizer_core::template::render(raw, &vars).context("could not apply templates to iru.name")
}

/// The jobs for `artifacts`, each name rendered in its crate's scope when
/// the workspace tags crates separately.
pub(crate) fn jobs(
    ctx: &mut Context,
    cfg: &IruConfig,
    artifacts: &[Artifact],
    types: &[Option<IruInstallType>],
) -> Result<Vec<Job>> {
    let scoped = anodizer_core::crate_scope::crates_tagged_separately(ctx);
    let mut out = Vec::with_capacity(artifacts.len());
    for (a, t) in artifacts.iter().zip(types) {
        let name = if scoped && ctx.config.find_crate(&a.crate_name).is_some() {
            crate::publisher_helpers::with_published_crate_scope(
                ctx,
                &a.crate_name,
                &anodizer_core::crate_scope::resolve_crate_tag,
                |ctx| render_name(ctx, cfg, a),
            )?
        } else {
            render_name(ctx, cfg, a)?
        };
        out.push(Job {
            path: a.path.clone(),
            file: a.name().to_string(),
            name,
            install_type: *t,
        });
    }
    Ok(out)
}

/// What the run would do to `job`, for the dry-run line.
fn plan_label(resolved: &Resolved) -> String {
    match &resolved.library_item_id {
        Some(id) => format!("update {id}"),
        None => "create".to_string(),
    }
}

/// Print the dry-run lines: one per artifact and a count.
pub(crate) fn dry_run(log: &StageLogger, resolved: &Resolved, jobs: &[Job]) {
    for job in jobs {
        log.status(&format!(
            "(dry-run) would upload {} to Iru {} as Custom App {} ({})",
            job.file,
            resolved.url.display(),
            job.name,
            plan_label(resolved)
        ));
    }
    log.status(&format!(
        "(dry-run) would publish {} to Iru {}",
        count_noun(jobs.len(), "Custom App", "Custom Apps"),
        resolved.url.display()
    ));
}

/// The form fields every save sends when set, bools as `true` / `false`.
fn optional_fields(cfg: &IruConfig, resolved: &Resolved, form: &mut Vec<(String, String)>) {
    let mut put = |k: &str, v: String| form.push((k.to_string(), v));
    for (key, value) in [
        ("unzip_location", cfg.unzip_location.clone()),
        ("audit_script", cfg.audit_script.clone()),
        ("preinstall_script", cfg.preinstall_script.clone()),
        ("postinstall_script", cfg.postinstall_script.clone()),
        ("self_service_category_id", resolved.category.clone()),
    ] {
        if let Some(v) = value {
            put(key, v);
        }
    }
    for (key, value) in [
        ("show_in_self_service", cfg.show_in_self_service),
        ("self_service_recommended", cfg.self_service_recommended),
        ("active", cfg.active),
        ("restart", cfg.restart),
    ] {
        if let Some(v) = value {
            put(key, v.to_string());
        }
    }
}

/// The create form: `file_key`, `name`, the install type and enforcement
/// with their defaults, then every set field.
pub(crate) fn create_form(
    cfg: &IruConfig,
    resolved: &Resolved,
    job: &Job,
    file_key: &str,
) -> Vec<(String, String)> {
    let install_type = job.install_type.unwrap_or(IruInstallType::Zip);
    let enforcement = cfg
        .install_enforcement
        .unwrap_or(IruInstallEnforcement::InstallOnce);
    let mut form = vec![
        ("file_key".to_string(), file_key.to_string()),
        ("name".to_string(), job.name.clone()),
        (
            "install_type".to_string(),
            install_type.as_str().to_string(),
        ),
        (
            "install_enforcement".to_string(),
            enforcement.as_str().to_string(),
        ),
    ];
    optional_fields(cfg, resolved, &mut form);
    form
}

/// The update form: `file_key`, then `name`, the install type and
/// enforcement only when configured, then every set field.
pub(crate) fn update_form(
    cfg: &IruConfig,
    resolved: &Resolved,
    job: &Job,
    file_key: &str,
) -> Vec<(String, String)> {
    let mut form = vec![("file_key".to_string(), file_key.to_string())];
    if cfg.name.as_deref().is_some_and(|n| !n.is_empty()) {
        form.push(("name".to_string(), job.name.clone()));
    }
    if let Some(t) = cfg.install_type {
        form.push(("install_type".to_string(), t.as_str().to_string()));
    }
    if let Some(e) = cfg.install_enforcement {
        form.push(("install_enforcement".to_string(), e.as_str().to_string()));
    }
    optional_fields(cfg, resolved, &mut form);
    form
}

/// What Iru already holds for the jobs of this run.
pub(crate) enum Remote {
    /// Create mode: the library's Custom Apps.
    Listed(Vec<CustomApp>),
    /// Update mode: the item named by `library_item_id`, `None` when Iru
    /// answered 404.
    Item(Option<CustomApp>),
    /// The probe failed; nothing is known.
    Unknown(String),
}

/// Read what Iru holds: the listing when creating, the item when updating.
/// A listed item named like one of `names` whose sha256 the listing leaves
/// out is read again on its own, since the item view may carry it.
pub(crate) fn probe_remote(api: &IruApi<'_>, resolved: &Resolved, names: &[&str]) -> Remote {
    let result = match &resolved.library_item_id {
        Some(id) => api.get(id).map(Remote::Item),
        None => api.list().map(|apps| {
            Remote::Listed(
                apps.into_iter()
                    .map(|app| {
                        if app.sha256.is_none() && names.contains(&app.name.as_str()) {
                            match api.get(&app.id) {
                                Ok(Some(full)) => full,
                                _ => app,
                            }
                        } else {
                            app
                        }
                    })
                    .collect(),
            )
        }),
    };
    result.unwrap_or_else(|e| Remote::Unknown(format!("{e:#}")))
}

/// The library item already holding `job`'s exact file, when Iru reports
/// its sha256.
pub(crate) fn existing<'r>(remote: &'r Remote, job: &Job, sha256: &str) -> Option<&'r CustomApp> {
    let same = |app: &&CustomApp| {
        app.sha256
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case(sha256))
    };
    match remote {
        Remote::Listed(apps) => apps.iter().filter(|a| a.name == job.name).find(same),
        Remote::Item(Some(app)) => Some(app).filter(same),
        Remote::Item(None) | Remote::Unknown(_) => None,
    }
}

/// Upload one job and save the Custom App. Runs on a worker thread, so it
/// reads nothing from the context.
pub(crate) fn publish_one(
    api: &IruApi<'_>,
    cfg: &IruConfig,
    resolved: &Resolved,
    job: &Job,
    previous: Option<&CustomApp>,
    sha256: &str,
    log: &StageLogger,
) -> Result<IruTargetSnapshot> {
    log.verbose(&format!("initializing upload {}", job.file));
    let ticket = api
        .init_upload(&job.file)
        .context("could not initialize upload")?;
    if let Ok(parsed) = reqwest::Url::parse(&ticket.post_url) {
        log.verbose(&format!(
            "uploading {} to {}",
            job.file,
            parsed.host_str().unwrap_or("the upload host")
        ));
    }
    api.upload_file(&ticket, &job.path, &job.file)
        .context("could not upload file")?;
    let (saved, mode) = match &resolved.library_item_id {
        Some(id) => (
            api.patch(id, &update_form(cfg, resolved, job, &ticket.file_key)),
            IruMode::Updated,
        ),
        None => (
            api.create(&create_form(cfg, resolved, job, &ticket.file_key)),
            IruMode::Created,
        ),
    };
    let saved = saved.context("could not save custom app")?;
    let id = resolved.library_item_id.clone().unwrap_or(saved.id.clone());
    let name = if saved.name.is_empty() {
        job.name.clone()
    } else {
        saved.name.clone()
    };
    log.status(&format!(
        "uploaded Custom App {name} to Iru {} ({} {id})",
        resolved.url.display(),
        if mode == IruMode::Created {
            "created"
        } else {
            "updated"
        }
    ));
    let previous_name = previous
        .map(|p| p.name.clone())
        .filter(|p| mode == IruMode::Updated && !p.is_empty() && *p != name);
    Ok(snapshot(
        resolved,
        job,
        &id,
        &name,
        sha256,
        mode,
        previous
            .filter(|_| mode == IruMode::Updated)
            .and_then(|p| p.file_key.clone()),
        previous_name,
    ))
}

/// The evidence entry for one Custom App.
#[allow(clippy::too_many_arguments)]
pub(crate) fn snapshot(
    resolved: &Resolved,
    job: &Job,
    id: &str,
    name: &str,
    sha256: &str,
    mode: IruMode,
    previous_file_key: Option<String>,
    previous_name: Option<String>,
) -> IruTargetSnapshot {
    IruTargetSnapshot {
        target: format!("{name} ({id})"),
        url: resolved.url.recorded(),
        url_carries_secret: resolved.url.carries_secret(),
        library_item_id: id.to_string(),
        name: name.to_string(),
        artifact: job.file.clone(),
        sha256: sha256.to_string(),
        mode,
        previous_file_key,
        previous_name,
        api_token_env_var: resolved.token_source.to_string(),
    }
}

/// The whole publish. Every Custom App saved is pushed onto `done` as it is
/// saved, so on an error the caller still holds what the run changed.
pub(crate) fn publish_to_iru(
    ctx: &mut Context,
    log: &StageLogger,
    done: &mut Vec<IruTargetSnapshot>,
) -> Result<()> {
    let cfg = ctx.config.iru.clone();
    if let Some(skip) = gate(ctx, &cfg)? {
        log.status(&skip.message);
        ctx.record_publisher_outcome(anodizer_core::PublisherOutcome::Skipped(skip.reason));
        return Ok(());
    }
    let resolved = resolve(ctx, &cfg)?;
    let artifacts = match select(ctx, &cfg) {
        Ok(a) => a,
        Err(skip) => {
            log.status(&skip.message);
            ctx.record_publisher_outcome(anodizer_core::PublisherOutcome::Skipped(skip.reason));
            return Ok(());
        }
    };
    if resolved.library_item_id.is_some() && artifacts.len() > 1 {
        bail!(
            "library_item_id is set, but {} artifacts matched: a Custom App holds a single file, so use iru.ids to select one artifact, or build a universal binary",
            artifacts.len()
        );
    }
    let types = check_artifacts(&cfg, &resolved, &artifacts)?;
    let jobs = jobs(ctx, &cfg, &artifacts, &types)?;

    if ctx.is_dry_run() {
        dry_run(log, &resolved, &jobs);
        ctx.record_publisher_outcome(anodizer_core::PublisherOutcome::Skipped(
            anodizer_core::SkipReason::DryRun,
        ));
        return Ok(());
    }

    let mut hashed = Vec::with_capacity(jobs.len());
    for job in &jobs {
        let sha = anodizer_core::hashing::sha256_file(&job.path).with_context(|| {
            format!(
                "could not read {}",
                anodizer_core::path_util::display_path(&job.path)
            )
        })?;
        hashed.push((job.clone(), sha));
    }

    let api = IruApi::new(
        &resolved.url,
        &resolved.token,
        ctx.retry_policy(),
        ctx.retry_deadline(),
        log,
    )?;
    let names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();
    let remote = probe_remote(&api, &resolved, &names);
    if let Remote::Unknown(reason) = &remote {
        // The PATCH replaces the item's file, and only the file key read
        // here lets a rollback put the old one back.
        if let Some(id) = &resolved.library_item_id {
            bail!(
                // not-a-credential: the API error, which prints its URL through RenderedUrl::display
                "could not read library item {id} before updating it, so a rollback could not restore its file: {reason}"
            );
        }
        log.verbose(&format!(
            // not-a-credential: the API error, which prints its URL through RenderedUrl::display
            "could not read the Iru library to find Custom Apps already uploaded ({reason})"
        ));
    }

    let mut pending = Vec::new();
    for (job, sha) in hashed {
        if let Some(app) = existing(&remote, &job, &sha) {
            // not-a-credential: the library item id Iru answered with
            log.status(&format!(
                "Custom App {} already on Iru ({})",
                job.name, app.id
            ));
            done.push(snapshot(
                &resolved,
                &job,
                &app.id,
                &job.name,
                &sha,
                IruMode::Existing,
                None,
                None,
            ));
        } else {
            pending.push((job, sha));
        }
    }
    let previous = match &remote {
        Remote::Item(item) => item.clone(),
        _ => None,
    };

    let parallelism = ctx.options.parallelism.max(1);
    let retry_scope = anodizer_core::retry::current_scope();
    let mut first_err = None;
    for chunk in pending.chunks(parallelism) {
        let results: Vec<Result<IruTargetSnapshot>> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|(job, sha)| {
                    let (api, cfg, resolved, previous) = (&api, &cfg, &resolved, &previous);
                    let retry_scope = retry_scope.clone();
                    scope.spawn(move || {
                        let _scope = anodizer_core::retry::RetryScope::inherit(retry_scope);
                        publish_one(api, cfg, resolved, job, previous.as_ref(), sha, log)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    anodizer_core::parallel::join_panic_to_err(h.join(), "iru upload")
                        .and_then(|r| r)
                })
                .collect()
        });
        for result in results {
            match result {
                Ok(target) => done.push(target),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if first_err.is_some() {
            break;
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    log.status(&closing_line(done, &resolved.url.display()));
    Ok(())
}

/// The run's last line: the Custom Apps created, updated and already
/// present, each count printed only when it is not zero, e.g. `created 1
/// Custom App, updated 1, 2 already present on Iru <url>`.
fn closing_line(done: &[IruTargetSnapshot], url: &str) -> String {
    let count = |mode: IruMode| done.iter().filter(|t| t.mode == mode).count();
    let mut parts: Vec<String> = Vec::new();
    for (mode, verb) in [
        (IruMode::Created, "created"),
        (IruMode::Updated, "updated"),
        (IruMode::Existing, ""),
    ] {
        let n = count(mode);
        if n == 0 {
            continue;
        }
        let number = if parts.is_empty() {
            count_noun(n, "Custom App", "Custom Apps")
        } else {
            n.to_string()
        };
        parts.push(if verb.is_empty() {
            format!("{number} already present")
        } else {
            format!("{verb} {number}")
        });
    }
    format!("{} on Iru {url}", parts.join(", "))
}
