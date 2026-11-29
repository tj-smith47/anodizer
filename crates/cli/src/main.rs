#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use anodizer_cli::{CheckCmd, Cli, Commands, TagSub, num_cpus};
use anodizer_core::context::{VALID_BUILD_SKIPS, validate_skip_values};

use clap::FromArgMatches;
use colored::Colorize;

mod commands;
mod determinism_harness;
mod pipeline;
pub mod timeout;

/// Render a deterministic usage/config error, emit the machine-readable
/// classification marker, and exit with the usage-error code so retry
/// wrappers do not burn attempts re-running an argv-determined failure.
fn exit_usage_error(msg: &str) -> ! {
    eprintln!("{}", anodizer_core::log::render_error(msg));
    eprintln!("{}", anodizer_core::error_class::CLASS_MARKER);
    anodizer_core::run::exit_ending_children(anodizer_core::error_class::EXIT_DETERMINISTIC);
}

/// Exit on a clap parse error. clap already exits 2 for usage errors (and 0
/// for --help/--version); this adds the classification marker line on the
/// error path so wrappers can classify without trusting the exit code.
fn exit_clap_error(e: clap::Error) -> ! {
    if e.use_stderr() {
        let _ = e.print();
        eprintln!("{}", anodizer_core::error_class::CLASS_MARKER);
        anodizer_core::run::exit_ending_children(anodizer_core::error_class::EXIT_DETERMINISTIC);
    }
    e.exit()
}

/// Parse a --timeout value or exit with an error message.
fn parse_timeout_or_exit(timeout: &str) -> std::time::Duration {
    timeout::parse_timeout(timeout).unwrap_or_else(|e| {
        exit_usage_error(&format!("invalid --timeout value '{timeout}': {e:#}"));
    })
}

/// Parse a comma-separated triple list (`--targets=...`) into the
/// canonical `Option<Vec<String>>` form consumed by `ReleaseOpts.targets`
/// and the Determinism Harness dispatcher.
///
/// Thin wrapper over `commands::helpers::parse_csv_list` that supplies
/// the `--targets`-shaped error hint. See that function for the full
/// trim / drop-empty / err-on-all-empty matrix.
fn parse_targets_csv(raw: Option<&str>) -> Result<Option<Vec<String>>, String> {
    commands::helpers::parse_csv_list(
        raw,
        "--targets=x86_64-unknown-linux-gnu,aarch64-unknown-linux-gnu",
    )
}

/// Resolve --single-target flag to the actual host target triple.
///
/// Honours the priority chain
/// (see `anodizer_core::partial::resolve_host_target_with_env`):
/// `TARGET=<triple>` > `GGOOS`/`GGOARCH` host-rewrite > `rustc -vV`.
/// CI jobs targeting a non-host triple can therefore drive
/// `--single-target` with `TARGET=x86_64-unknown-linux-musl` without
/// changing the runner's actual architecture — the same escape
/// hatch as a single-target build.
///
/// The resolved triple is also exported as `TARGET=<triple>` to the
/// process environment so any downstream hook subprocess (`hooks.before`,
/// per-build `pre`/`post`) inherits the active target — parity with
/// the partial-target resolution for the rest
/// of the pipeline.
fn resolve_single_target(single_target: bool) -> Option<String> {
    if !single_target {
        return None;
    }
    match anodizer_core::partial::resolve_host_target() {
        Ok(triple) => {
            eprintln!(
                "{}",
                anodizer_core::log::render_note(&format!(
                    "building only for host target: {triple}"
                ))
            );
            // SAFETY: single-threaded CLI startup, well before any
            // worker threads or pipeline workers spawn. Setting `TARGET`
            // here is required so user hooks see the resolved triple,
            // single-target build behaviour.
            unsafe {
                std::env::set_var("TARGET", &triple);
            }
            Some(triple)
        }
        Err(e) => {
            eprintln!(
                "{}",
                anodizer_core::log::render_error(&format!("failed to detect host target: {e:#}"))
            );
            anodizer_core::run::exit_ending_children(anodizer_core::error_class::EXIT_FAILURE);
        }
    }
}

/// Enable ANSI color output in non-TTY CI environments that still render
/// color in logs (GitHub Actions, GitLab, CircleCI, most modern systems).
///
/// The `colored` crate auto-disables when stderr is not a real TTY, which
/// means every CI run would show plain text. GitHub Actions, like cargo,
/// preserves ANSI escapes in the log stream and renders them in the web
/// UI, so the right behaviour is "force color when a CI environment is
/// detected, unless the user has opted out via NO_COLOR".
fn enable_ci_colors() {
    // Honour the user's explicit opt-out first.
    if std::env::var_os("NO_COLOR").is_some() {
        return;
    }
    // Respect explicit overrides — ANODIZER_COLOR or CLICOLOR_FORCE.
    if let Ok(val) = std::env::var("ANODIZER_COLOR") {
        match val.as_str() {
            "always" => {
                colored::control::set_override(true);
                return;
            }
            "never" => {
                colored::control::set_override(false);
                return;
            }
            _ => {}
        }
    }
    // Auto-enable in common CI environments.
    let ci_envs = ["GITHUB_ACTIONS", "GITLAB_CI", "CIRCLECI", "BUILDKITE", "CI"];
    if ci_envs
        .iter()
        .any(|key| anodizer_core::env_source::var_is_ci(key))
    {
        colored::control::set_override(true);
    }
}

/// `tracing` event formatter that renders library-side `warn!`/`error!`
/// in the exact visual shape of [`anodizer_core::log::StageLogger`] — a
/// bold `Warning` / `Error` gutter label followed by the event's message —
/// with NO ` WARN ` ansi level badge and NO `key=value` field/target
/// clutter. This is the single output authority: the few user-facing
/// warnings emitted from pure-library code paths (config validation,
/// defaults merge) that have no `StageLogger` in scope therefore look
/// identical to logger output instead of the default subscriber's
/// `2026-… WARN target: msg key=value` line, which previously
/// interleaved a third warning shape into release stderr.
struct StageStyleFormat;

/// Field visitor that captures only the `message` field of a tracing
/// event, discarding all structured `key=value` fields so they never
/// reach the rendered line.
#[derive(Default)]
struct MessageVisitor {
    message: String,
}

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        // Only the synthetic `message` field is rendered; every structured
        // `key=value` field is dropped here so it never reaches the line.
        // The `message` arrives as `tracing`'s `format_args!` result, whose
        // `Debug` impl is identical to its `Display` (no surrounding
        // quotes) — so a string message renders cleanly. Any stray quoting
        // (e.g. a future caller passing `?msg`) is stripped defensively so
        // the user never sees a `"…"`-wrapped warning.
        if field.name() == "message" {
            self.message = strip_debug_quotes(format!("{value:?}"));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        }
    }
}

/// Strip a single layer of `Debug` quoting from `s` if it is genuinely a
/// `Debug`-encoded string wrapper, so a message that arrived as `"text"`
/// (the `{value:?}` rendering of `text`) renders as `text`. A no-op for the
/// common case where `tracing`'s `format_args!` `Debug` already produced an
/// unquoted message.
///
/// Only strips when the result round-trips: the unescaped inner content,
/// re-rendered through `Debug`, must reproduce `s` exactly. This preserves a
/// legitimately-quoted value (e.g. a message whose actual text is `"quoted"`,
/// where the quotes are content rather than `Debug` framing) untouched —
/// blindly trimming surrounding quotes would mangle it.
fn strip_debug_quotes(s: String) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = s[1..s.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\");
        if format!("{inner:?}") == s {
            return inner;
        }
    }
    s
}

impl<S, N> tracing_subscriber::fmt::FormatEvent<S, N> for StageStyleFormat
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'a> tracing_subscriber::fmt::FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
        mut writer: tracing_subscriber::fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        use tracing::Level;

        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);

        // Render through the same `core::log` helpers the StageLogger uses,
        // so a loggerless library warn carries the identical palette, label,
        // AND section indent as the surrounding `[stage]` lines (one output
        // authority). warn (and the rare info/debug that slip past the
        // filter) all render under the Warning style; only ERROR uses Error.
        let line = if *event.metadata().level() == Level::ERROR {
            anodizer_core::log::render_error(&visitor.message)
        } else {
            anodizer_core::log::render_warning(&visitor.message)
        };
        writeln!(writer, "{line}")
    }
}

/// Initialize tracing for `tracing::warn!`/`info!`/`debug!` calls inside the
/// pure-library code paths (e.g. `defaults_merge`). Honours `RUST_LOG` for
/// per-module filtering; falls back to `warn` so config-validation warnings
/// show up in CI even without a configured filter. Writes to stderr without
/// timestamps, in `StageLogger` visual style, so library warnings match the
/// pipeline's own logger output (one output authority).
fn init_tracing() {
    use tracing_subscriber::filter::LevelFilter;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, Layer, fmt};
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    // The counter carries its own WARN filter so `RUST_LOG=error` can hide
    // deprecation lines from stderr without changing the `check config`
    // verdict.
    let _ = tracing_subscriber::registry()
        .with(
            fmt::layer()
                .with_writer(std::io::stderr)
                .event_format(StageStyleFormat)
                .with_filter(filter),
        )
        .with(DeprecationCounter.with_filter(LevelFilter::WARN))
        .try_init();
}

/// Number of `DEPRECATION:` warnings logged so far in this process. `check
/// config` reads it to say the config is valid but uses deprecated
/// properties.
pub(crate) static DEPRECATION_WARNINGS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Tracing layer that counts `DEPRECATION:` warnings into
/// [`DEPRECATION_WARNINGS`].
struct DeprecationCounter;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for DeprecationCounter {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        if visitor.message.starts_with("DEPRECATION:") {
            DEPRECATION_WARNINGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

fn main() {
    // Install `ring` as the rustls provider before any TLS path runs. The
    // dependency graph links two CryptoProviders (ring + the aws-lc-rs that rustls 0.23
    // defaults transitive TLS users to); rustls panics on the first bare
    // builder unless the process default is chosen up front. See
    // `anodizer_core::tls`.
    anodizer_core::tls::install_default_crypto_provider();

    // Windows' default main-thread stack is 1 MiB; Linux and macOS default
    // to 8 MiB. anodizer's deepest call chains (recursive config/defaults
    // merge, Tera template rendering, the release pipeline's nested stage
    // dispatch) need more than 1 MiB, so the same binary that runs cleanly
    // on Unix overflows the stack on Windows (STATUS_STACK_OVERFLOW,
    // exit 0xC00000FD). Run the real entry point on a worker thread with a
    // generous stack so every command behaves identically across platforms.
    // `run` exits through `exit_ending_children` itself on every non-success path, so
    // a clean join means a successful fall-through; a panic on the worker is
    // already printed by the default panic hook, and exiting 101 mirrors
    // Rust's main-thread-panic behaviour.
    let worker = std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(run)
        .expect("spawn anodizer worker thread");
    if worker.join().is_err() {
        anodizer_core::run::exit_ending_children(anodizer_core::error_class::EXIT_PANIC);
    }
}

fn run() {
    enable_ci_colors();
    init_tracing();

    // Propagate an EXTERNAL SIGTERM/SIGINT (GitHub Actions cancel, runner
    // job-timeout, operator Ctrl-C) to every group-isolated child subtree
    // before anodizer exits, so a hung snapcraft/docker/git tree is not
    // orphaned to hold the CI runner open after anodizer is gone. Installed
    // before any pipeline subprocess spawns.
    anodizer_core::run::install_termination_handler();

    let brontes_cfg = anodizer_cli::mcp::config();
    let augmented = anodizer_cli::build_cli();
    let matches = augmented
        .clone()
        .try_get_matches()
        .unwrap_or_else(|e| exit_clap_error(e));

    if let Some(("mcp", sub)) = matches.subcommand() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|e| {
                eprintln!(
                    "{}",
                    anodizer_core::log::render_error(&format!(
                        "failed to start tokio runtime: {e}"
                    ))
                );
                anodizer_core::run::exit_ending_children(anodizer_core::error_class::EXIT_FAILURE);
            });
        let result = rt.block_on(brontes::handle(sub, &augmented, Some(&brontes_cfg)));
        match result {
            Ok(()) => {
                anodizer_core::run::exit_ending_children(anodizer_core::error_class::EXIT_SUCCESS)
            }
            Err(e) => {
                eprintln!("{}", anodizer_core::log::render_error(&e.to_string()));
                anodizer_core::run::exit_ending_children(anodizer_core::error_class::EXIT_FAILURE);
            }
        }
    }

    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| exit_clap_error(e));
    cli.config = commands::helpers::enter_config_root(cli.config.take()).unwrap_or_else(|e| {
        eprintln!("{}", anodizer_core::log::render_error(&format!("{e:#}")));
        anodizer_core::run::exit_ending_children(anodizer_core::error_class::EXIT_FAILURE);
    });

    // No subcommand given: print help and exit 0. Required for package-manager
    // validators (winget, chocolatey) that smoke-test the installed binary
    // with no args and treat any non-zero exit code as an installation
    // failure.
    let command = match cli.command.take() {
        Some(c) => c,
        None => {
            let _ = augmented.clone().print_help();
            println!();
            return;
        }
    };

    let result = match command {
        Commands::Release {
            crate_names,
            all,
            force,
            snapshot,
            nightly,
            dry_run,
            clean,
            skip,
            publishers,
            token,
            timeout,
            parallelism,
            auto_snapshot,
            single_target,
            targets,
            host_targets,
            release_notes,
            workspace,
            draft,
            release_header,
            release_header_tmpl,
            release_footer,
            release_footer_tmpl,
            release_notes_tmpl,
            fail_fast,
            split,
            merge,
            publish_only,
            prepare,
            announce_only,
            resume_release,
            replace_existing,
            no_post_publish_poll,
            no_gate_submitter,
            simulate_failure,
            show_skipped,
            allow_nondeterministic,
            summary_json,
            allow_ai_failure,
            allow_snapshot_publish,
            // Removed flags: the clap value parser rejects them before any
            // value can end up here, so there is nothing to dispatch on.
            removed_rollback: _,
            removed_rollback_only: _,
            removed_from_run: _,
            removed_no_failure_policy: _,
        } => {
            let duration = parse_timeout_or_exit(&timeout);

            // Resolve --auto-snapshot: if set and repo is dirty, force snapshot mode
            let effective_snapshot = if !snapshot
                && auto_snapshot
                && anodizer_core::git::is_git_dirty_in(&commands::helpers::config_root_for(
                    cli.config.as_deref(),
                )) {
                eprintln!(
                    "{}",
                    anodizer_core::log::render_note(
                        "repo is dirty, automatically enabling snapshot mode"
                    )
                );
                true
            } else {
                snapshot
            };

            // --host-targets silently drops the targets this host can't
            // cross-compile (apple targets off a non-mac), which is only ever
            // safe when no real release is produced. Gate it to snapshot /
            // dry-run so a real release can never ship a partial target set.
            if host_targets && !effective_snapshot && !dry_run {
                exit_usage_error(
                    "--host-targets is only valid with --snapshot or --dry-run: \
                     it skips configured targets this host cannot build, which would \
                     ship an incomplete real release. Add --snapshot (or --dry-run), \
                     or run on a host that can build every configured target.",
                );
            }

            let resolved_single_target = resolve_single_target(single_target);

            // --targets=<csv> mirrors --stages=<csv>: comma-split, trim,
            // drop empty tokens (trailing-comma tolerance), error on the
            // all-empty case so the user sees the typo. Conflict with
            // --single-target is enforced at the clap level.
            let resolved_targets = match parse_targets_csv(targets.as_deref()) {
                Ok(v) => v,
                Err(msg) => exit_usage_error(&msg),
            };

            // `--publishers` (allowlist) AND `--skip` (unified stage/publisher
            // denylist) are validated together against the drift-proof valid
            // name set before any irreversible work. A typo here would either
            // silently publish nothing (empty effective allowlist) or fail to
            // skip an intended publisher — both one-way-door hazards.
            if let Err(msg) =
                anodizer_stage_publish::registry::validate_publisher_selection(&publishers, &skip)
            {
                exit_usage_error(&msg);
            }

            let parallelism = parallelism.unwrap_or_else(num_cpus);
            timeout::run_with_timeout(duration, || {
                commands::release::run(commands::release::ReleaseOpts {
                    crate_names,
                    all,
                    force,
                    snapshot: effective_snapshot,
                    nightly,
                    dry_run,
                    clean,
                    skip,
                    publishers,
                    token,
                    verbose: cli.is_verbose(),
                    debug: cli.debug,
                    quiet: cli.is_quiet(),
                    config_override: cli.config.clone(),
                    parallelism,
                    single_target: resolved_single_target,
                    targets: resolved_targets,
                    host_targets,
                    release_notes,
                    release_notes_tmpl,
                    workspace,
                    draft,
                    release_header,
                    release_header_tmpl,
                    release_footer,
                    release_footer_tmpl,
                    fail_fast,
                    split,
                    merge,
                    publish_only,
                    strict: cli.strict,
                    prepare,
                    announce_only,
                    resume_release,
                    replace_existing,
                    no_post_publish_poll,
                    no_gate_submitter,
                    simulate_failure,
                    show_skipped,
                    allow_nondeterministic,
                    summary_json,
                    allow_ai_failure,
                    allow_snapshot_publish,
                })
            })
        }
        Commands::Build {
            crate_names,
            timeout,
            parallelism,
            single_target,
            workspace,
            output,
            skip,
        } => {
            let duration = parse_timeout_or_exit(&timeout);
            let parallelism = parallelism.unwrap_or_else(num_cpus);
            let config_override = cli.config.clone();
            let resolved_single_target = resolve_single_target(single_target);
            let verbose = cli.is_verbose();
            let debug = cli.debug;
            let quiet = cli.is_quiet();

            if let Err(msg) = validate_skip_values(&skip, &VALID_BUILD_SKIPS) {
                exit_usage_error(&msg);
            }

            timeout::run_with_timeout(duration, move || {
                commands::build::run(commands::build::BuildOpts {
                    crate_names,
                    config_override,
                    verbose,
                    debug,
                    quiet,
                    parallelism,
                    single_target: resolved_single_target,
                    workspace,
                    output,
                    skip,
                })
            })
        }
        Commands::Check { cmd } => match cmd {
            CheckCmd::Config {
                workspace,
                skip,
                publishers,
            } => {
                // `--skip` validates against the KNOWN stage/publisher vocabulary
                // here (no config needed): a typo'd skip token is a typo regardless
                // of what the active config enables. `--publishers` is validated
                // downstream in `config::run` against the CONFIGURED set, which
                // requires the loaded config — so `--skip` (only) is checked here.
                if let Err(msg) =
                    anodizer_stage_publish::registry::validate_publisher_selection(&[], &skip)
                {
                    exit_usage_error(&msg);
                }
                commands::check::config::run(
                    cli.config.as_deref(),
                    workspace.as_deref(),
                    &publishers,
                    cli.strict,
                    cli.is_verbose(),
                    cli.debug,
                    cli.is_quiet(),
                )
            }
            CheckCmd::Determinism(args) => commands::check::determinism::run(
                args,
                cli.config.as_deref(),
                cli.is_verbose(),
                cli.debug,
                cli.is_quiet(),
            ),
            CheckCmd::VersionFiles => commands::check::version_files::run(
                cli.config.as_deref(),
                cli.is_verbose(),
                cli.debug,
                cli.is_quiet(),
            ),
        },
        Commands::Init {
            version_files,
            exclude,
            yes,
        } => {
            if version_files {
                commands::init::enroll_version_files(
                    cli.config.as_deref(),
                    exclude,
                    yes,
                    cli.is_verbose(),
                    cli.debug,
                    cli.is_quiet(),
                )
            } else {
                commands::init::run()
            }
        }
        Commands::Changelog {
            range,
            format,
            write,
            crate_name,
            snapshot,
        } => commands::changelog::run(commands::changelog::ChangelogOpts {
            crate_name,
            range,
            format,
            write,
            snapshot,
            config_override: cli.config.clone(),
            verbose: cli.is_verbose(),
            debug: cli.debug,
            quiet: cli.is_quiet(),
        }),
        Commands::Completion { shell } => commands::completion::run(shell),
        Commands::Healthcheck => commands::healthcheck::run(),
        Commands::Preflight {
            json,
            skip,
            publishers,
            publish_only,
            token,
        } => commands::preflight::run(commands::preflight::PreflightOpts {
            config_override: cli.config.clone(),
            json,
            skip,
            publishers,
            publish_only,
            token,
            quiet: cli.is_quiet(),
            verbose: cli.is_verbose(),
            debug: cli.debug,
        }),
        Commands::Man => {
            let cmd = anodizer_cli::build_cli();
            let man = clap_mangen::Man::new(cmd);
            let mut buf = Vec::new();
            man.render(&mut buf)
                .map_err(|e| anyhow::anyhow!("failed to render man page: {}", e))
                .and_then(|()| {
                    std::io::Write::write_all(&mut std::io::stdout(), &buf)
                        .map_err(|e| anyhow::anyhow!("failed to write man page: {}", e))
                })
        }
        Commands::Jsonschema => commands::jsonschema::run(),
        Commands::Targets { json, crate_names } => {
            commands::targets::run(commands::targets::TargetsOpts {
                json,
                crate_names,
                config_override: cli.config.clone(),
            })
        }
        Commands::Vocabulary { json } => {
            commands::vocabulary::run(commands::vocabulary::VocabularyOpts { json })
        }
        Commands::Tools {
            json,
            publish_only,
            skip,
            publishers,
        } => commands::tools::run(commands::tools::ToolsOpts {
            config_override: cli.config.clone(),
            json,
            publish_only,
            skip,
            publishers,
            quiet: cli.is_quiet(),
            verbose: cli.is_verbose(),
            debug: cli.debug,
        }),
        Commands::ResolveTag { tag, json } => {
            commands::resolve_tag::run(commands::resolve_tag::ResolveTagOpts {
                tag,
                json,
                config_override: cli.config.clone(),
            })
        }
        Commands::Tag {
            dry_run,
            custom_tag,
            version_override,
            default_bump,
            crate_name,
            push,
            no_push,
            push_tags_only,
            sign,
            no_sign,
            push_remote,
            push_dry_run,
            changelog,
            sub,
        } => match sub {
            Some(TagSub::Rollback {
                sha,
                dry_run: rb_dry_run,
                no_push: rb_no_push,
                force,
                all_tags,
                scope,
                mode,
                branch,
            }) => {
                use commands::tag::rollback::{Mode, RollbackOpts, Scope};
                // Every rejection below is argv-determined: exit with the
                // deterministic usage code + marker so retry wrappers do not
                // burn attempts re-running an invocation that can never differ.
                //
                // The --push family lives on the parent `tag` command, so
                // `tag rollback --push` parses but has no meaning here — reject
                // it loudly rather than silently ignoring it.
                if push || no_push || push_tags_only || push_dry_run || push_remote.is_some() {
                    exit_usage_error(
                        "the --push family (--push/--no-push/--push-tags-only/\
                         --push-remote/--push-dry-run) \
                         applies to `anodizer tag`, not `tag rollback`",
                    );
                }
                if changelog {
                    exit_usage_error("--changelog applies to `anodizer tag`, not `tag rollback`");
                }
                if sign || no_sign {
                    exit_usage_error(
                        "--sign / --no-sign apply to `anodizer tag`, not `tag rollback`",
                    );
                }
                if version_override.is_some() {
                    exit_usage_error("--version applies to `anodizer tag`, not `tag rollback`");
                }
                let scope: Scope = scope
                    .parse()
                    .unwrap_or_else(|e: String| exit_usage_error(&format!("invalid --scope: {e}")));
                let mode: Mode = mode
                    .parse()
                    .unwrap_or_else(|e: String| exit_usage_error(&format!("invalid --mode: {e}")));
                commands::tag::rollback::run(RollbackOpts {
                    config: cli.config.clone(),
                    sha,
                    dry_run: rb_dry_run,
                    no_push: rb_no_push,
                    force,
                    all_tags,
                    scope,
                    mode,
                    branch,
                    verbose: cli.is_verbose(),
                    debug: cli.debug,
                    quiet: cli.is_quiet(),
                })
            }
            None => commands::tag::run(commands::tag::TagOpts {
                dry_run,
                custom_tag,
                version_override,
                default_bump,
                crate_name,
                push,
                no_push,
                push_tags_only,
                sign,
                no_sign,
                push_remote,
                push_dry_run,
                changelog,
                config_override: cli.config.clone(),
                verbose: cli.is_verbose(),
                debug: cli.debug,
                quiet: cli.is_quiet(),
                strict: cli.strict,
            }),
        },
        Commands::Continue {
            merge,
            dist,
            dry_run,
            skip,
            publishers,
            token,
        } => {
            // `continue` runs the same `build_publish_pipeline()` as `publish`
            // and dispatches the same irreversible publishers, so it must
            // validate `--publishers` / `--skip` before dispatch — a typo here
            // (`--skip=nmp`) would silently fail to deselect a publisher, the
            // exact one-way-door hazard the validation exists to prevent.
            if let Err(msg) =
                anodizer_stage_publish::registry::validate_publisher_selection(&publishers, &skip)
            {
                exit_usage_error(&msg);
            }
            commands::continue_cmd::run(commands::continue_cmd::ContinueOpts {
                dist,
                dry_run,
                skip,
                publishers,
                token,
                config_override: cli.config.clone(),
                verbose: cli.is_verbose(),
                debug: cli.debug,
                quiet: cli.is_quiet(),
                merge,
            })
        }
        Commands::Publish {
            dry_run,
            token,
            dist,
            merge,
            show_skipped,
            skip,
            publishers,
        } => {
            if let Err(msg) =
                anodizer_stage_publish::registry::validate_publisher_selection(&publishers, &skip)
            {
                exit_usage_error(&msg);
            }
            commands::publish_cmd::run(commands::publish_cmd::PublishOpts {
                dry_run,
                token,
                dist,
                config_override: cli.config.clone(),
                verbose: cli.is_verbose(),
                debug: cli.debug,
                quiet: cli.is_quiet(),
                merge,
                show_skipped,
                skip,
                publishers,
            })
        }
        Commands::Promote {
            to,
            from,
            publishers,
            version_selector,
            from_run,
            dry_run,
        } => commands::promote::run(commands::promote::PromoteOpts {
            to,
            from,
            publishers,
            version: version_selector,
            from_run,
            dry_run,
            config_override: cli.config.clone(),
            verbose: cli.is_verbose(),
            debug: cli.debug,
            quiet: cli.is_quiet(),
        }),
        Commands::Bump {
            level_or_version,
            package,
            workspace,
            exclude,
            pre,
            default_bump,
            exact,
            allow_dirty,
            yes,
            dry_run,
            commit,
            changelog,
            sign,
            commit_message,
            output,
        } => commands::bump::run(commands::bump::BumpOpts {
            level_or_version,
            package,
            workspace,
            exclude,
            pre,
            default_bump,
            exact,
            allow_dirty,
            yes,
            dry_run,
            commit,
            changelog,
            sign,
            commit_message,
            output,
            config_override: cli.config.clone(),
            verbose: cli.is_verbose(),
            debug: cli.debug,
            quiet: cli.is_quiet(),
            strict: cli.strict,
        }),
        Commands::Announce {
            dry_run,
            dist,
            token,
            skip,
            merge,
        } => commands::announce_cmd::run(commands::announce_cmd::AnnounceOpts {
            dry_run,
            dist,
            token,
            skip,
            config_override: cli.config.clone(),
            verbose: cli.is_verbose(),
            debug: cli.debug,
            quiet: cli.is_quiet(),
            merge,
        }),
        Commands::Notify {
            message,
            publishers,
            skip,
            raw,
            allow_secrets,
            dry_run,
        } => commands::notify::run(commands::notify::NotifyOpts {
            message,
            publishers: if publishers.is_empty() {
                None
            } else {
                Some(publishers)
            },
            skip,
            raw,
            allow_secrets,
            config_override: cli.config.clone(),
            verbose: cli.is_verbose(),
            debug: cli.debug,
            quiet: cli.is_quiet(),
            dry_run,
        }),
    };
    if let Err(e) = result {
        eprintln!("{}", anodizer_core::log::render_error(&e.to_string()));
        // Print the error chain
        for cause in e.chain().skip(1) {
            eprintln!("  {} {}", "caused by:".dimmed(), cause);
        }
        if anodizer_core::error_class::is_deterministic(&e) {
            eprintln!("{}", anodizer_core::error_class::CLASS_MARKER);
            anodizer_core::run::exit_ending_children(
                anodizer_core::error_class::EXIT_DETERMINISTIC,
            );
        }
        anodizer_core::run::exit_ending_children(anodizer_core::error_class::EXIT_FAILURE);
    }
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_cli::num_cpus;
    use clap::{CommandFactory, Parser};

    #[test]
    fn strip_debug_quotes_unwraps_debug_encoded_string() {
        // `format!("{:?}", "hello")` yields `"hello"`; strip restores `hello`.
        assert_eq!(strip_debug_quotes(format!("{:?}", "hello")), "hello");
        // Embedded quotes/backslashes survive the round-trip unescape.
        let raw = "a\"b\\c";
        assert_eq!(strip_debug_quotes(format!("{raw:?}")), raw);
    }

    #[test]
    fn strip_debug_quotes_preserves_legitimately_quoted_value() {
        // A value whose surrounding quotes are content (not Debug framing):
        // `"a"b"` has an unescaped interior quote, so it cannot be a Debug
        // string literal and must survive untouched. The old blind-trim
        // would have mangled it to `a"b`.
        let legit = "\"a\"b\"".to_string();
        assert_eq!(strip_debug_quotes(legit.clone()), legit);
    }

    #[test]
    fn strip_debug_quotes_leaves_unquoted_input_alone() {
        assert_eq!(
            strip_debug_quotes("plain message".to_string()),
            "plain message"
        );
    }

    #[test]
    fn test_cli_parses_release_with_new_flags() {
        let cli = Cli::try_parse_from([
            "anodizer",
            "release",
            "--parallelism",
            "8",
            "--auto-snapshot",
            "--single-target",
            "--release-notes",
            "/tmp/notes.md",
        ]);
        assert!(
            cli.is_ok(),
            "CLI should parse release with new flags: {:?}",
            cli.err()
        );
    }

    #[test]
    fn test_cli_parses_release_with_prepare_flag() {
        // `--prepare`: local prep stages, no upstream publish.
        let cli = Cli::try_parse_from(["anodizer", "release", "--prepare"]);
        assert!(
            cli.is_ok(),
            "CLI should parse --prepare: {:?}",
            cli.as_ref().err()
        );
        if let Ok(c) = cli
            && let Some(Commands::Release { prepare, .. }) = c.command
        {
            assert!(prepare, "prepare bool should be true");
        } else {
            panic!("expected Release command with prepare=true");
        }
    }

    #[test]
    fn test_cli_parses_release_parallelism_short() {
        let cli = Cli::try_parse_from(["anodizer", "release", "-p", "2"]);
        assert!(
            cli.is_ok(),
            "CLI should parse -p shorthand: {:?}",
            cli.err()
        );
    }

    #[test]
    fn test_cli_parses_build_with_new_flags() {
        let cli =
            Cli::try_parse_from(["anodizer", "build", "--parallelism", "4", "--single-target"]);
        assert!(
            cli.is_ok(),
            "CLI should parse build with new flags: {:?}",
            cli.err()
        );
    }

    #[test]
    fn test_cli_parses_completion() {
        let cli = Cli::try_parse_from(["anodizer", "completion", "bash"]);
        assert!(
            cli.is_ok(),
            "CLI should parse completion command: {:?}",
            cli.err()
        );
    }

    #[test]
    fn test_cli_parses_healthcheck() {
        let cli = Cli::try_parse_from(["anodizer", "healthcheck"]);
        assert!(
            cli.is_ok(),
            "CLI should parse healthcheck command: {:?}",
            cli.err()
        );
    }

    #[test]
    fn test_cli_release_default_parallelism() {
        let cli = Cli::try_parse_from(["anodizer", "release"]).unwrap();
        if let Some(Commands::Release { parallelism, .. }) = cli.command {
            assert!(
                parallelism.is_none(),
                "default parallelism should be None (auto-detect), got {:?}",
                parallelism
            );
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_cli_build_default_parallelism() {
        let cli = Cli::try_parse_from(["anodizer", "build"]).unwrap();
        if let Some(Commands::Build { parallelism, .. }) = cli.command {
            assert!(
                parallelism.is_none(),
                "default parallelism should be None (auto-detect), got {:?}",
                parallelism
            );
        } else {
            panic!("expected Build command");
        }
    }

    #[test]
    fn test_num_cpus_returns_positive() {
        assert!(num_cpus() >= 1, "num_cpus should return at least 1");
    }

    #[test]
    fn test_detect_host_target_returns_triple() {
        let result = anodizer_cli::detect_host_target();
        assert!(
            result.is_ok(),
            "detect_host_target should succeed: {:?}",
            result.err()
        );
        let triple = result.unwrap();
        assert!(!triple.is_empty(), "host target triple should not be empty");
        // A target triple should contain at least two dashes (e.g., x86_64-unknown-linux-gnu)
        assert!(
            triple.contains('-'),
            "host target triple should contain dashes: {}",
            triple
        );
    }

    #[test]
    fn test_completion_shells_are_accepted() {
        for shell in ["bash", "zsh", "fish", "powershell"] {
            let cli = Cli::try_parse_from(["anodizer", "completion", shell]);
            assert!(
                cli.is_ok(),
                "CLI should accept completion for {}: {:?}",
                shell,
                cli.err()
            );
        }
    }

    #[test]
    fn test_help_output_contains_new_commands() {
        let mut cmd = Cli::command();
        let help = cmd.render_help().to_string();
        assert!(
            help.contains("completion"),
            "help should mention completion command"
        );
        assert!(
            help.contains("healthcheck"),
            "help should mention healthcheck command"
        );
        assert!(help.contains("tag"), "help should mention tag command");
        assert!(
            help.contains("jsonschema"),
            "help should mention jsonschema command"
        );
        assert!(
            help.contains("targets"),
            "help should mention targets command"
        );
    }

    #[test]
    fn test_cli_parses_targets_json() {
        let cli = Cli::try_parse_from(["anodizer", "targets", "--json"]);
        assert!(
            cli.is_ok(),
            "CLI should parse targets --json: {:?}",
            cli.err()
        );
        if let Some(Commands::Targets { json, crate_names }) = cli.unwrap().command {
            assert!(json, "--json should be true");
            assert!(crate_names.is_empty(), "crate_names should default empty");
        } else {
            panic!("expected Targets command");
        }
    }

    #[test]
    fn test_cli_parses_targets_crate_filter() {
        let cli = Cli::try_parse_from(["anodizer", "targets", "--crate", "core", "--crate", "cli"]);
        assert!(
            cli.is_ok(),
            "CLI should parse targets --crate: {:?}",
            cli.err()
        );
        if let Some(Commands::Targets { crate_names, .. }) = cli.unwrap().command {
            assert_eq!(crate_names, vec!["core".to_string(), "cli".to_string()]);
        } else {
            panic!("expected Targets command");
        }
    }

    #[test]
    fn test_cli_parses_jsonschema() {
        let cli = Cli::try_parse_from(["anodizer", "jsonschema"]);
        assert!(
            cli.is_ok(),
            "CLI should parse jsonschema command: {:?}",
            cli.err()
        );
    }

    #[test]
    fn test_cli_parses_tag_dry_run() {
        let cli = Cli::try_parse_from(["anodizer", "tag", "--dry-run"]);
        assert!(
            cli.is_ok(),
            "CLI should parse tag --dry-run: {:?}",
            cli.err()
        );
        if let Some(Commands::Tag { dry_run, .. }) = cli.unwrap().command {
            assert!(dry_run);
        } else {
            panic!("expected Tag command");
        }
    }

    #[test]
    fn test_cli_parses_tag_custom_tag() {
        let cli = Cli::try_parse_from(["anodizer", "tag", "--custom-tag", "v5.0.0"]);
        assert!(
            cli.is_ok(),
            "CLI should parse tag --custom-tag: {:?}",
            cli.err()
        );
        if let Some(Commands::Tag { custom_tag, .. }) = cli.unwrap().command {
            assert_eq!(custom_tag, Some("v5.0.0".to_string()));
        } else {
            panic!("expected Tag command");
        }
    }

    #[test]
    fn test_cli_parses_tag_version_override() {
        let cli = Cli::try_parse_from(["anodizer", "tag", "--version", "v1.2.3"]);
        assert!(
            cli.is_ok(),
            "CLI should parse tag --version: {:?}",
            cli.err()
        );
        if let Some(Commands::Tag {
            version_override, ..
        }) = cli.unwrap().command
        {
            assert_eq!(version_override, Some("v1.2.3".to_string()));
        } else {
            panic!("expected Tag command");
        }
    }

    #[test]
    fn test_cli_parses_tag_default_bump() {
        let cli = Cli::try_parse_from(["anodizer", "tag", "--default-bump", "major"]);
        assert!(
            cli.is_ok(),
            "CLI should parse tag --default-bump: {:?}",
            cli.err()
        );
        if let Some(Commands::Tag { default_bump, .. }) = cli.unwrap().command {
            assert_eq!(default_bump, Some("major".to_string()));
        } else {
            panic!("expected Tag command");
        }
    }

    #[test]
    fn test_cli_parses_tag_crate_flag() {
        let cli = Cli::try_parse_from(["anodizer", "tag", "--crate", "my-lib"]);
        assert!(cli.is_ok(), "CLI should parse tag --crate: {:?}", cli.err());
        if let Some(Commands::Tag { crate_name, .. }) = cli.unwrap().command {
            assert_eq!(crate_name, Some("my-lib".to_string()));
        } else {
            panic!("expected Tag command");
        }
    }

    #[test]
    fn test_cli_parses_tag_all_flags() {
        let cli = Cli::try_parse_from([
            "anodizer",
            "tag",
            "--dry-run",
            "--custom-tag",
            "v2.0.0",
            "--default-bump",
            "patch",
            "--crate",
            "core",
        ]);
        assert!(
            cli.is_ok(),
            "CLI should parse tag with all flags: {:?}",
            cli.err()
        );
    }

    #[test]
    fn test_cli_parses_tag_rollback_bare() {
        let cli = Cli::try_parse_from(["anodizer", "tag", "rollback"]);
        assert!(
            cli.is_ok(),
            "CLI should parse tag rollback: {:?}",
            cli.err()
        );
        if let Some(Commands::Tag { sub, .. }) = cli.unwrap().command {
            assert!(matches!(sub, Some(TagSub::Rollback { .. })));
        } else {
            panic!("expected Tag command");
        }
    }

    #[test]
    fn test_cli_parses_tag_rollback_flags() {
        let cli = Cli::try_parse_from([
            "anodizer",
            "tag",
            "rollback",
            "deadbeef",
            "--dry-run",
            "--no-push",
            "--force",
            "--all-tags",
            "--scope",
            "lockstep",
            "--mode",
            "reset",
            "--branch",
            "master",
        ]);
        assert!(
            cli.is_ok(),
            "CLI should parse tag rollback with flags: {:?}",
            cli.err()
        );
        if let Some(Commands::Tag {
            sub:
                Some(TagSub::Rollback {
                    sha,
                    dry_run,
                    no_push,
                    force,
                    all_tags,
                    scope,
                    mode,
                    branch,
                }),
            ..
        }) = cli.unwrap().command
        {
            assert_eq!(sha.as_deref(), Some("deadbeef"));
            assert!(dry_run);
            assert!(no_push);
            assert!(force);
            assert!(all_tags);
            assert_eq!(scope, "lockstep");
            assert_eq!(mode, "reset");
            assert_eq!(branch.as_deref(), Some("master"));
        } else {
            panic!("expected Tag command with Rollback sub");
        }
    }

    /// `--branch` help must describe what `resolve_push_branch` actually
    /// does. It auto-resolves via `git branch -r --contains <bump_sha>`,
    /// which covers the ordinary CI tag-push case, so calling the flag
    /// "required" there sends operators hunting for a value they don't need
    /// — and hides the two cases where it genuinely is needed.
    #[test]
    fn tag_rollback_branch_help_matches_the_auto_resolution_it_documents() {
        let mut cmd = Cli::command();
        let help = cmd
            .find_subcommand_mut("tag")
            .expect("tag subcommand")
            .find_subcommand_mut("rollback")
            .expect("tag rollback subcommand")
            .render_long_help()
            .to_string();
        assert!(
            help.contains("auto-resolved"),
            "--branch help must say the branch is auto-resolved: {help}"
        );
        assert!(
            !help.contains("Required when HEAD is detached"),
            "--branch help must not claim it is required in the ordinary CI case: {help}"
        );
    }

    #[test]
    fn test_cli_parses_release_nightly_flag() {
        let cli = Cli::try_parse_from(["anodizer", "release", "--nightly"]);
        assert!(
            cli.is_ok(),
            "CLI should parse release --nightly: {:?}",
            cli.err()
        );
        if let Some(Commands::Release { nightly, .. }) = cli.unwrap().command {
            assert!(nightly, "--nightly flag should be true");
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_cli_nightly_defaults_false() {
        let cli = Cli::try_parse_from(["anodizer", "release"]).unwrap();
        if let Some(Commands::Release { nightly, .. }) = cli.command {
            assert!(!nightly, "--nightly should default to false");
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_help_output_contains_nightly_flag() {
        let mut cmd = Cli::command();
        // Check the release subcommand help for --nightly
        let release_help = cmd
            .find_subcommand_mut("release")
            .expect("release subcommand should exist")
            .render_help()
            .to_string();
        assert!(
            release_help.contains("--nightly"),
            "release help should mention --nightly flag, got: {}",
            release_help
        );
    }

    #[test]
    fn test_cli_parses_release_workspace_flag() {
        let cli = Cli::try_parse_from(["anodizer", "release", "--workspace", "frontend"]);
        assert!(
            cli.is_ok(),
            "CLI should parse release --workspace: {:?}",
            cli.err()
        );
        if let Some(Commands::Release { workspace, .. }) = cli.unwrap().command {
            assert_eq!(workspace, Some("frontend".to_string()));
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_cli_release_workspace_defaults_none() {
        let cli = Cli::try_parse_from(["anodizer", "release"]).unwrap();
        if let Some(Commands::Release { workspace, .. }) = cli.command {
            assert!(workspace.is_none(), "--workspace should default to None");
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_help_output_contains_workspace_flag() {
        let mut cmd = Cli::command();
        let release_help = cmd
            .find_subcommand_mut("release")
            .expect("release subcommand should exist")
            .render_help()
            .to_string();
        assert!(
            release_help.contains("--workspace"),
            "release help should mention --workspace flag, got: {}",
            release_help
        );
    }

    // Build --workspace tests

    #[test]
    fn test_cli_parses_build_workspace_flag() {
        let cli = Cli::try_parse_from(["anodizer", "build", "--workspace", "frontend"]);
        assert!(
            cli.is_ok(),
            "CLI should parse build --workspace: {:?}",
            cli.err()
        );
        if let Some(Commands::Build { workspace, .. }) = cli.unwrap().command {
            assert_eq!(workspace, Some("frontend".to_string()));
        } else {
            panic!("expected Build command");
        }
    }

    #[test]
    fn test_cli_build_workspace_defaults_none() {
        let cli = Cli::try_parse_from(["anodizer", "build"]).unwrap();
        if let Some(Commands::Build { workspace, .. }) = cli.command {
            assert!(
                workspace.is_none(),
                "build --workspace should default to None"
            );
        } else {
            panic!("expected Build command");
        }
    }

    #[test]
    fn test_help_output_build_contains_workspace_flag() {
        let mut cmd = Cli::command();
        let build_help = cmd
            .find_subcommand_mut("build")
            .expect("build subcommand should exist")
            .render_help()
            .to_string();
        assert!(
            build_help.contains("--workspace"),
            "build help should mention --workspace flag, got: {}",
            build_help
        );
    }

    // Check subcommand tests

    #[test]
    fn check_config_accepts_workspace_flag() {
        let cli = Cli::try_parse_from(["anodizer", "check", "config", "--workspace", "backend"]);
        assert!(
            cli.is_ok(),
            "CLI should parse check config --workspace: {:?}",
            cli.err()
        );
        if let Some(Commands::Check { cmd }) = cli.unwrap().command {
            match cmd {
                CheckCmd::Config { workspace, .. } => {
                    assert_eq!(workspace, Some("backend".to_string()));
                }
                _ => panic!("expected Check::Config command"),
            }
        } else {
            panic!("expected Check command");
        }
    }

    #[test]
    fn check_config_workspace_defaults_none() {
        let cli = Cli::try_parse_from(["anodizer", "check", "config"]).unwrap();
        if let Some(Commands::Check { cmd }) = cli.command {
            match cmd {
                CheckCmd::Config { workspace, .. } => {
                    assert!(
                        workspace.is_none(),
                        "check config --workspace should default to None"
                    );
                }
                _ => panic!("expected Check::Config command"),
            }
        } else {
            panic!("expected Check command");
        }
    }

    #[test]
    fn check_determinism_parses_runs() {
        let cli = Cli::try_parse_from(["anodizer", "check", "determinism", "--runs", "3"]);
        assert!(
            cli.is_ok(),
            "CLI should parse check determinism --runs: {:?}",
            cli.err()
        );
        if let Some(Commands::Check { cmd }) = cli.unwrap().command {
            match cmd {
                CheckCmd::Determinism(args) => {
                    assert_eq!(args.runs, 3);
                }
                _ => panic!("expected Check::Determinism command"),
            }
        } else {
            panic!("expected Check command");
        }
    }

    #[test]
    fn check_determinism_default_runs_is_2() {
        let cli = Cli::try_parse_from(["anodizer", "check", "determinism"]).unwrap();
        if let Some(Commands::Check { cmd }) = cli.command {
            match cmd {
                CheckCmd::Determinism(args) => {
                    assert_eq!(args.runs, 2, "default --runs should be 2");
                }
                _ => panic!("expected Check::Determinism command"),
            }
        } else {
            panic!("expected Check command");
        }
    }

    #[test]
    fn bare_check_prints_help_or_errors() {
        // Bare `anodizer check` (no subcommand) should fail to parse — clap's
        // default for a required subcommand. Either prints help or errors;
        // both are acceptable as long as no Commands::Check is produced.
        let result = Cli::try_parse_from(["anodizer", "check"]);
        assert!(
            result.is_err(),
            "bare `anodizer check` should error (subcommand required), got: {:?}",
            result.ok().and_then(|c| c.command.map(|_| "parsed"))
        );
    }

    #[test]
    fn test_help_output_check_subcommand_lists_leaves() {
        let mut cmd = Cli::command();
        let check_help = cmd
            .find_subcommand_mut("check")
            .expect("check subcommand should exist")
            .render_help()
            .to_string();
        assert!(
            check_help.contains("config"),
            "check help should list 'config' subcommand, got: {}",
            check_help
        );
        assert!(
            check_help.contains("determinism"),
            "check help should list 'determinism' subcommand, got: {}",
            check_help
        );
    }

    #[test]
    fn test_cli_parses_quiet_flag() {
        // --quiet long form
        let cli = Cli::try_parse_from(["anodizer", "--quiet", "release"]);
        assert!(cli.is_ok(), "CLI should parse --quiet: {:?}", cli.err());
        assert!(cli.unwrap().quiet > 0, "--quiet should set quiet to true");

        // -q short form
        let cli = Cli::try_parse_from(["anodizer", "-q", "release"]);
        assert!(cli.is_ok(), "CLI should parse -q: {:?}", cli.err());
        assert!(cli.unwrap().quiet > 0, "-q should set quiet to true");

        // quiet defaults to false
        let cli = Cli::try_parse_from(["anodizer", "release"]).unwrap();
        assert!(cli.quiet == 0, "quiet should default to false");
    }

    #[test]
    fn test_cli_parses_release_draft_flag() {
        let cli = Cli::try_parse_from(["anodizer", "release", "--draft"]);
        assert!(cli.is_ok(), "CLI should parse --draft: {:?}", cli.err());
        if let Some(Commands::Release { draft, .. }) = cli.unwrap().command {
            assert!(draft, "--draft should be true");
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_cli_draft_defaults_false() {
        let cli = Cli::try_parse_from(["anodizer", "release"]).unwrap();
        if let Some(Commands::Release { draft, .. }) = cli.command {
            assert!(!draft, "--draft should default to false");
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_cli_parses_release_header_footer() {
        let cli = Cli::try_parse_from([
            "anodizer",
            "release",
            "--release-header",
            "/tmp/header.md",
            "--release-footer",
            "/tmp/footer.md",
        ]);
        assert!(
            cli.is_ok(),
            "CLI should parse --release-header/--release-footer: {:?}",
            cli.err()
        );
        if let Some(Commands::Release {
            release_header,
            release_footer,
            ..
        }) = cli.unwrap().command
        {
            assert_eq!(
                release_header,
                Some(anodizer_core::path_util::absolute_from_caller(
                    std::path::Path::new("/tmp/header.md")
                ))
            );
            assert_eq!(
                release_footer,
                Some(anodizer_core::path_util::absolute_from_caller(
                    std::path::Path::new("/tmp/footer.md")
                ))
            );
        } else {
            panic!("expected Release command");
        }
    }

    // Split/merge CLI flag tests

    #[test]
    fn test_cli_parses_release_split_flag() {
        let cli = Cli::try_parse_from(["anodizer", "release", "--split"]);
        assert!(cli.is_ok(), "CLI should parse --split: {:?}", cli.err());
        if let Some(Commands::Release { split, merge, .. }) = cli.unwrap().command {
            assert!(split, "--split should be true");
            assert!(!merge, "--merge should be false");
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_cli_parses_release_merge_flag() {
        let cli = Cli::try_parse_from(["anodizer", "release", "--merge"]);
        assert!(cli.is_ok(), "CLI should parse --merge: {:?}", cli.err());
        if let Some(Commands::Release { split, merge, .. }) = cli.unwrap().command {
            assert!(!split, "--split should be false");
            assert!(merge, "--merge should be true");
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_cli_split_merge_default_false() {
        let cli = Cli::try_parse_from(["anodizer", "release"]).unwrap();
        if let Some(Commands::Release { split, merge, .. }) = cli.command {
            assert!(!split, "--split should default to false");
            assert!(!merge, "--merge should default to false");
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_cli_split_with_single_target() {
        let cli = Cli::try_parse_from(["anodizer", "release", "--split", "--single-target"]);
        assert!(
            cli.is_ok(),
            "CLI should parse --split --single-target: {:?}",
            cli.err()
        );
        if let Some(Commands::Release {
            split,
            single_target,
            ..
        }) = cli.unwrap().command
        {
            assert!(split);
            assert!(single_target);
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn host_targets_parses_with_snapshot() {
        let cli = Cli::try_parse_from(["anodizer", "release", "--snapshot", "--host-targets"]);
        assert!(
            cli.is_ok(),
            "CLI should parse --snapshot --host-targets: {:?}",
            cli.err()
        );
        if let Some(Commands::Release {
            host_targets,
            snapshot,
            ..
        }) = cli.unwrap().command
        {
            assert!(host_targets, "host_targets flag should be true");
            assert!(snapshot);
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn host_targets_conflicts_with_single_target() {
        let cli = Cli::try_parse_from(["anodizer", "release", "--host-targets", "--single-target"]);
        assert!(
            cli.is_err(),
            "--host-targets and --single-target must be mutually exclusive"
        );
    }

    #[test]
    fn host_targets_conflicts_with_targets() {
        let cli = Cli::try_parse_from([
            "anodizer",
            "release",
            "--host-targets",
            "--targets=x86_64-unknown-linux-gnu",
        ]);
        assert!(
            cli.is_err(),
            "--host-targets and --targets must be mutually exclusive"
        );
    }

    #[test]
    fn test_help_output_contains_split_merge_flags() {
        let mut cmd = Cli::command();
        let release_help = cmd
            .find_subcommand_mut("release")
            .expect("release subcommand should exist")
            .render_help()
            .to_string();
        assert!(
            release_help.contains("--split"),
            "release help should mention --split flag, got: {}",
            release_help
        );
        assert!(
            release_help.contains("--merge"),
            "release help should mention --merge flag, got: {}",
            release_help
        );
    }

    // New CLI flag tests

    #[test]
    fn test_cli_parses_fail_fast() {
        let cli = Cli::try_parse_from(["anodizer", "release", "--fail-fast"]);
        assert!(cli.is_ok(), "CLI should parse --fail-fast: {:?}", cli.err());
        if let Some(Commands::Release { fail_fast, .. }) = cli.unwrap().command {
            assert!(fail_fast, "--fail-fast should be true");
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_cli_fail_fast_defaults_false() {
        let cli = Cli::try_parse_from(["anodizer", "release"]).unwrap();
        if let Some(Commands::Release { fail_fast, .. }) = cli.command {
            assert!(!fail_fast, "--fail-fast should default to false");
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn test_cli_parses_release_notes_tmpl() {
        let cli = Cli::try_parse_from([
            "anodizer",
            "release",
            "--release-notes-tmpl",
            "/tmp/notes.md.tmpl",
        ]);
        assert!(
            cli.is_ok(),
            "CLI should parse --release-notes-tmpl: {:?}",
            cli.err()
        );
        if let Some(Commands::Release {
            release_notes_tmpl, ..
        }) = cli.unwrap().command
        {
            assert_eq!(
                release_notes_tmpl,
                Some(anodizer_core::path_util::absolute_from_caller(
                    std::path::Path::new("/tmp/notes.md.tmpl")
                ))
            );
        } else {
            panic!("expected Release command");
        }
    }

    /// Every `PathBuf` flag is parsed by `caller_path`, so a `-f` run, which
    /// moves into its config's directory, still reads the path from where the
    /// command was typed. `-f` itself is made absolute by `enter_config_root`.
    #[test]
    fn every_path_flag_is_read_from_the_directory_the_command_was_typed_in() {
        fn walk(
            cmd: &clap::Command,
            path: &mut Vec<String>,
            found: &mut Vec<(Vec<String>, clap::Arg)>,
        ) {
            for arg in cmd.get_arguments() {
                if arg.get_value_parser().type_id()
                    == clap::builder::ValueParser::path_buf().type_id()
                    && arg.get_id() != "config"
                {
                    found.push((path.clone(), arg.clone()));
                }
            }
            for sub in cmd.get_subcommands() {
                path.push(sub.get_name().to_string());
                walk(sub, path, found);
                path.pop();
            }
        }
        let root = Cli::command();
        let mut found = Vec::new();
        walk(&root, &mut Vec::new(), &mut found);
        let mut checked = Vec::new();
        for (path, arg) in &found {
            let long = arg.get_long().expect("a path flag has a long name");
            let mut argv: Vec<String> = vec!["anodizer".into()];
            argv.extend(path.iter().cloned());
            argv.push(format!("--{long}"));
            argv.push("rel/typed.txt".into());
            let mut matches = root
                .clone()
                .try_get_matches_from(&argv)
                .unwrap_or_else(|e| panic!("{argv:?} does not parse: {e}"));
            for name in path {
                matches = matches
                    .subcommand_matches(name)
                    .unwrap_or_else(|| panic!("{argv:?}: no {name} matches"))
                    .clone();
            }
            let value = matches
                .get_one::<std::path::PathBuf>(arg.get_id().as_str())
                .unwrap_or_else(|| panic!("{argv:?}: --{long} holds no path"));
            assert!(
                value.is_absolute(),
                "{} --{long} is read against the config's directory after -f moves there; give it value_parser = crate::caller_path",
                path.join(" ")
            );
            assert_eq!(
                anodizer_core::path_util::display_as_typed(value),
                std::path::Path::new("rel/typed.txt").display().to_string(),
                "--{long} prints as typed"
            );
            checked.push(format!("{} --{long}", path.join(" ")));
        }
        // The whole population, so a flag that stops taking a path or a new
        // one fails here and on the page that lists them.
        const PATH_FLAGS: [&str; 13] = [
            "announce --dist",
            "build --output",
            "check determinism --preserve-dist",
            "check determinism --report",
            "continue --dist",
            "publish --dist",
            "release --release-footer",
            "release --release-footer-tmpl",
            "release --release-header",
            "release --release-header-tmpl",
            "release --release-notes",
            "release --release-notes-tmpl",
            "release --summary-json",
        ];
        checked.sort();
        assert_eq!(checked, PATH_FLAGS, "the path flags changed");
        let page = anodizer_core::test_helpers::docs_pages::read_docs_page(
            "getting-started/how-it-works.md",
        );
        let listed = page
            .split("The flags this covers are ")
            .nth(1)
            .and_then(|rest| rest.split("\n\n").next())
            .expect("how-it-works.md lists the path flags");
        let named: std::collections::BTreeSet<&str> = listed
            .split('`')
            .skip(1)
            .step_by(2)
            .filter_map(|span| span.split_whitespace().last())
            .filter(|word| word.starts_with("--"))
            .collect();
        let longs: std::collections::BTreeSet<&str> = PATH_FLAGS
            .iter()
            .filter_map(|flag| flag.split_whitespace().last())
            .collect();
        assert_eq!(
            named, longs,
            "how-it-works.md lists exactly the flags read from where the command was typed"
        );
    }

    #[test]
    fn test_cli_parses_build_output() {
        let cli = Cli::try_parse_from(["anodizer", "build", "-o", "./myapp"]);
        assert!(cli.is_ok(), "CLI should parse build -o: {:?}", cli.err());
        if let Some(Commands::Build { output, .. }) = cli.unwrap().command {
            assert_eq!(
                output,
                Some(anodizer_core::path_util::absolute_from_caller(
                    std::path::Path::new("./myapp")
                ))
            );
        } else {
            panic!("expected Build command");
        }
    }

    #[test]
    fn test_cli_parses_build_output_long() {
        let cli = Cli::try_parse_from(["anodizer", "build", "--output", "/usr/local/bin/myapp"]);
        assert!(
            cli.is_ok(),
            "CLI should parse build --output: {:?}",
            cli.err()
        );
        if let Some(Commands::Build { output, .. }) = cli.unwrap().command {
            assert_eq!(
                output,
                Some(anodizer_core::path_util::absolute_from_caller(
                    std::path::Path::new("/usr/local/bin/myapp")
                ))
            );
        } else {
            panic!("expected Build command");
        }
    }

    #[test]
    fn test_cli_parses_man_command() {
        let cli = Cli::try_parse_from(["anodizer", "man"]);
        assert!(cli.is_ok(), "CLI should parse man command: {:?}", cli.err());
        assert!(matches!(cli.unwrap().command, Some(Commands::Man)));
    }

    #[test]
    fn test_help_output_contains_new_flags() {
        let mut cmd = Cli::command();
        let release_help = cmd
            .find_subcommand_mut("release")
            .expect("release subcommand should exist")
            .render_help()
            .to_string();
        assert!(
            release_help.contains("--fail-fast"),
            "release help should mention --fail-fast"
        );
        assert!(
            release_help.contains("--release-notes-tmpl"),
            "release help should mention --release-notes-tmpl"
        );

        let mut cmd2 = Cli::command();
        let build_help = cmd2
            .find_subcommand_mut("build")
            .expect("build subcommand should exist")
            .render_help()
            .to_string();
        assert!(
            build_help.contains("--output"),
            "build help should mention --output"
        );
    }

    #[test]
    fn test_cli_split_merge_mutually_exclusive() {
        let result = Cli::try_parse_from(["anodizer", "release", "--split", "--merge"]);
        assert!(
            result.is_err(),
            "--split and --merge should be mutually exclusive"
        );
        let err = match result {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected error"),
        };
        assert!(
            err.contains("--split") || err.contains("--merge") || err.contains("cannot be used"),
            "error should mention the conflicting flags: {}",
            err
        );
    }

    #[test]
    fn test_cli_release_crate_workspace_mutually_exclusive() {
        let result = Cli::try_parse_from([
            "anodizer",
            "release",
            "--crate",
            "foo",
            "--workspace",
            "bar",
        ]);
        assert!(
            result.is_err(),
            "--crate and --workspace should be mutually exclusive on release"
        );
        let err = match result {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected error"),
        };
        assert!(
            err.contains("--crate")
                || err.contains("--workspace")
                || err.contains("cannot be used"),
            "error should mention the conflicting flags: {}",
            err
        );
    }

    #[test]
    fn test_cli_build_crate_workspace_mutually_exclusive() {
        let result =
            Cli::try_parse_from(["anodizer", "build", "--crate", "foo", "--workspace", "bar"]);
        assert!(
            result.is_err(),
            "--crate and --workspace should be mutually exclusive on build"
        );
        let err = match result {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected error"),
        };
        assert!(
            err.contains("--crate")
                || err.contains("--workspace")
                || err.contains("cannot be used"),
            "error should mention the conflicting flags: {}",
            err
        );
    }

    #[test]
    fn test_cli_check_config_workspace_has_no_crate_conflict() {
        // Check config has --workspace but no --crate, so no conflict applies.
        let result = Cli::try_parse_from(["anodizer", "check", "config", "--workspace", "bar"]);
        assert!(
            result.is_ok(),
            "check config --workspace should parse successfully: {:?}",
            result.err()
        );
    }

    // Release-resilience CLI flag tests

    #[test]
    fn release_parses_no_gate_submitter_flag() {
        let cli =
            Cli::try_parse_from(["anodizer", "release", "--no-gate-submitter"]).expect("parses");
        if let Some(Commands::Release {
            no_gate_submitter, ..
        }) = cli.command
        {
            assert!(no_gate_submitter, "--no-gate-submitter should be true");
        } else {
            panic!("expected Release command");
        }
    }

    /// The automatic-rollback flags were removed with the policy it
    /// drove. A script still passing one must be rejected at parse time AND
    /// told what replaced it — a bare `is_err()` would also pass if clap
    /// rejected the flag for an unrelated reason (a typo'd `long`, a
    /// conflicts_with clash), and the pre-fix behavior even suggested the
    /// unrelated `--prepare-only` for `--rollback-only`.
    #[test]
    fn release_rejects_removed_rollback_flags() {
        for argv in [
            vec!["anodizer", "release", "--rollback", "none"],
            vec!["anodizer", "release", "--rollback", "best-effort"],
            vec!["anodizer", "release", "--rollback-only"],
            vec![
                "anodizer",
                "release",
                "--rollback-only",
                "--from-run",
                "v1.0.0",
            ],
            vec!["anodizer", "release", "--from-run", "v1.0.0"],
            vec!["anodizer", "release", "--no-failure-policy"],
        ] {
            let err = Cli::try_parse_from(argv.clone())
                .err()
                .unwrap_or_else(|| panic!("{argv:?} must be rejected — the flag was removed"));
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{argv:?} must be rejected by the removed-flag parser, got {:?}",
                err.kind()
            );
            let rendered = err.to_string();
            assert!(
                rendered.contains("re-running `anodizer release`")
                    && rendered.contains("anodizer tag rollback"),
                "{argv:?} must carry the migration, got: {rendered}"
            );
            assert!(
                !rendered.contains("--prepare-only"),
                "{argv:?} must not suggest the unrelated --prepare-only, got: {rendered}"
            );
        }
    }

    #[test]
    fn release_simulate_failure_repeatable() {
        let cli = Cli::try_parse_from([
            "anodizer",
            "release",
            "--simulate-failure",
            "foo",
            "--simulate-failure",
            "bar",
        ])
        .expect("parses");
        if let Some(Commands::Release {
            simulate_failure, ..
        }) = cli.command
        {
            assert_eq!(simulate_failure, vec!["foo".to_string(), "bar".to_string()]);
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn promote_from_run_rejects_path_traversal() {
        // `--from-run` is joined into a filesystem path by the run-report
        // reader; clap's value_parser must reject any operator-typed value
        // that could traverse out of <dist>/run-*/. The error must be reported
        // at parse time so no work runs with a poisoned id.
        for bad in [
            "../etc/passwd",
            "foo/bar",
            "foo\\bar",
            "..",
            ".",
            "/abs",
            "", // clap may or may not reach the parser for empty; both outcomes are errors
            "foo bar",
            "foo;rm",
        ] {
            // `--to` is supplied so a missing-required-argument error can
            // never stand in for the value_parser's rejection — the parser
            // is the only thing left that can fail this parse.
            let Err(err) =
                Cli::try_parse_from(["anodizer", "promote", "--to", "stable", "--from-run", bad])
            else {
                panic!("--from-run={bad:?} must be rejected at parse time");
            };
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ValueValidation,
                "--from-run={:?} must fail the run-id value_parser, got {:?}",
                bad,
                err.kind()
            );
        }
    }

    #[test]
    fn promote_from_run_accepts_normal_ids() {
        // The happy-path shapes a real run_id might take. These should
        // PARSE successfully (the command may still fail later because
        // the report.json doesn't exist on disk; that's a runtime
        // concern, not a parse-time one).
        for good in [
            "abc123",
            "v1.2.3",
            "run-2026-05-14",
            "_local-test",
            "DEADBEEF",
        ] {
            let result =
                Cli::try_parse_from(["anodizer", "promote", "--to", "stable", "--from-run", good]);
            assert!(
                result.is_ok(),
                "--from-run={:?} should parse, got {:?}",
                good,
                result.err()
            );
        }
    }

    #[test]
    fn release_parses_allow_nondeterministic_repeatable() {
        let cli = Cli::try_parse_from([
            "anodizer",
            "release",
            "--allow-nondeterministic",
            "foo.rpm=tool-bug",
            "--allow-nondeterministic",
            "bar.deb=other-reason",
        ])
        .expect("parses");
        if let Some(Commands::Release {
            allow_nondeterministic,
            ..
        }) = cli.command
        {
            assert_eq!(
                allow_nondeterministic,
                vec![
                    "foo.rpm=tool-bug".to_string(),
                    "bar.deb=other-reason".to_string(),
                ]
            );
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn release_parses_summary_json() {
        let cli =
            Cli::try_parse_from(["anodizer", "release", "--summary-json", "/tmp/summary.json"])
                .expect("parses");
        if let Some(Commands::Release { summary_json, .. }) = cli.command {
            assert_eq!(
                summary_json,
                Some(anodizer_core::path_util::absolute_from_caller(
                    std::path::Path::new("/tmp/summary.json")
                ))
            );
        } else {
            panic!("expected Release command");
        }
    }

    #[test]
    fn release_help_lists_resilience_flags() {
        let mut cmd = Cli::command();
        let release_help = cmd
            .find_subcommand_mut("release")
            .expect("release subcommand should exist")
            .render_help()
            .to_string();
        for flag in [
            "--no-gate-submitter",
            "--allow-nondeterministic",
            "--summary-json",
        ] {
            assert!(
                release_help.contains(flag),
                "release help should mention {} flag",
                flag
            );
        }
        // The automatic-rollback flags are gone; a stale help entry would
        // advertise a flag the parser rejects.
        for removed in ["--rollback", "--rollback-only", "--from-run"] {
            assert!(
                !release_help.contains(removed),
                "release help must NOT mention the removed {} flag",
                removed
            );
        }
        // --simulate-failure is hidden; it should NOT appear in --help.
        assert!(
            !release_help.contains("--simulate-failure"),
            "release help should NOT mention --simulate-failure (it's hide=true)"
        );
    }

    /// Convergent re-run is the operational contract of this command — it is
    /// how a failed release is recovered, and the reason a repeated
    /// invocation is safe. An operator reading `release --help` and finding
    /// no mention of it has to guess, and the wrong guess (a manual cleanup
    /// before retrying) is destructive.
    #[test]
    fn release_help_states_the_convergent_rerun_contract() {
        let mut cmd = Cli::command();
        // `render_long_help` is what `--help` prints; `render_help` is the
        // `-h` form, which by clap convention carries only the summary line.
        let release_help = cmd
            .find_subcommand_mut("release")
            .expect("release subcommand should exist")
            .render_long_help()
            .to_string();
        // Single words only: the renderer hard-wraps to the terminal width,
        // so a multi-word phrase can straddle a line break at any width.
        for word in ["Re-running", "converges", "DIVERGED", "rollback`"] {
            assert!(
                release_help.contains(word),
                "release help must state the convergent re-run contract (missing {word:?})"
            );
        }
    }
}
