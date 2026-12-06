//! Hermetic child-subprocess env construction for the harness.
//!
//! Owns the platform-specific allow-list / deny-list policy:
//!
//! - **Linux / macOS**: explicit identity-only [`HARNESS_ENV_ALLOWLIST`].
//! - **Windows**: inherit everything, then drop credentials, workflow
//!   internals, and `GITHUB_*` / `RUNNER_*` namespace state via
//!   `windows_env_should_drop`.
//!
//! Plus the per-target MSVC determinism flag injection (`/Brepro` /
//! `/OPT:NOICF` / `/INCREMENTAL:NO` / `/DEBUG:NONE` / strip=symbols),
//! `--remap-path-prefix` for worktree-path elision, and the rustup /
//! signing-keys plumbing.

use anodizer_core::env_source::{EnvSource, ProcessEnvSource};
use anodizer_core::harness_signing::EphemeralSigningKeys;
use std::collections::HashMap;
use std::path::Path;

/// Explicit allow-list of host env vars the harness propagates into the
/// child build subprocess.
///
/// Two policy goals:
///
/// 1. **No credentials leak through.** Earlier shape was
///    `k.starts_with("GITHUB_")`, which would inherit `GITHUB_TOKEN` (the
///    OAuth token) and any future `GITHUB_PASSWORD`-style sibling. The
///    harness skips every token-consuming stage today, so the leak is
///    latent — but a future stage added to the build phase (e.g. a
///    registry-prefetch step) would silently acquire network creds inside
///    a supposedly-hermetic build.
///
/// 2. **Identity, not credentials.** Each entry below is either an
///    informational field (`GITHUB_REPOSITORY`, `RUNNER_OS`) or a build-
///    script identity input (`GITHUB_SHA`, `GITHUB_REF`). Nothing here
///    grants the child process network reach.
///
/// Adding a new var here must be justified as identity-only; cred-bearing
/// vars belong in `crates/core/src/user_command.rs`'s sandboxed env
/// whitelist, not the harness's inheritance set.
///
/// This list is the contract on **all** platforms. On Windows,
/// [`build_subprocess_env`] additionally inherits the rest of the host env
/// minus everything covered by `windows_env_should_drop`.
pub(super) const HARNESS_ENV_ALLOWLIST: &[&str] = &[
    // Toolchain identity. RUSTUP_TOOLCHAIN is forwarded whenever it is set:
    // the release build's cargo inherits it the same way, and it overrides
    // every toolchain file there too, root and per crate. Forwarding it only
    // when it differs from the worktree root's toolchain file would let a
    // crate's own file pick another compiler than a release started in the
    // same environment uses.
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    // CI signal (overridden to "true" below if unset).
    "CI",
    // Operator color preferences. The child's stderr is inherited into
    // the harness's own stream, so the parent's color contract must
    // extend to the child — without these the sealed CI=true would
    // force color in the child even when the operator set NO_COLOR.
    "NO_COLOR",
    "ANODIZER_COLOR",
    // GitHub Actions identity vars — owner/repo, commit, refs, run #.
    "GITHUB_REPOSITORY",
    "GITHUB_SHA",
    "GITHUB_REF",
    "GITHUB_REF_NAME",
    "GITHUB_RUN_ID",
    "GITHUB_RUN_NUMBER",
    "GITHUB_WORKFLOW",
    "GITHUB_ACTOR",
    // Runner identity — OS / arch / hostname for build-script `cfg!()`.
    "RUNNER_OS",
    "RUNNER_ARCH",
    "RUNNER_NAME",
];

/// Credential-bearing env vars the Windows inherit-everything pass MUST
/// drop. The explicit list is the contract; the
/// [`windows_env_should_drop`] suffix sweep is the defense-in-depth net
/// for vars not named here.
#[cfg(windows)]
const WINDOWS_ENV_DENYLIST: &[&str] = &[
    // GitHub Actions / generic Git credentials.
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GH_PAT",
    // Cargo / publish credentials.
    "CARGO_REGISTRY_TOKEN",
    "CARGO_REGISTRIES_CRATES_IO_TOKEN",
    // Cloud / store credentials.
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GCP_SERVICE_ACCOUNT_KEY",
    "AZURE_CLIENT_SECRET",
    // Anodizer-publisher credentials.
    "CHOCOLATEY_API_KEY",
    "DOCKER_TOKEN",
    "DOCKERHUB_TOKEN",
    "GPG_PRIVATE_KEY",
    "GPG_PASSPHRASE",
    "COSIGN_KEY",
    "COSIGN_PASSWORD",
    "SNAPCRAFT_STORE_CREDENTIALS",
    "CLOUDSMITH_TOKEN",
    "MCP_GITHUB_TOKEN",
    "SMTP_PASSWORD",
    "ARTIFACTORY_TOKEN",
    "APK_PRIVATE_KEY",
    // Runner workflow-internal.
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_RUNTIME_URL",
    "ACTIONS_CACHE_URL",
    "ACTIONS_RESULTS_URL",
    "RUNNER_TOKEN",
];

/// True when `key` names an env var the Windows inherit-everything pass
/// must drop. The predicate covers two distinct contracts:
///
/// 1. **Credentials / workflow-internal state** — vars whose value grants
///    network reach, signing authority, or store-publishing rights, plus
///    GH Actions workflow internals that pollute the child env.
/// 2. **Hermeticity** — vars in the `GITHUB_*` / `RUNNER_*` namespaces that
///    are NOT on [`HARNESS_ENV_ALLOWLIST`]. The allow-list captures the
///    identity-only subset (repo / sha / refs / run #, os / arch /
///    hostname); the rest of those namespaces is host workflow state
///    (`RUNNER_TEMP`, `RUNNER_TOOL_CACHE`, `RUNNER_WORKSPACE`,
///    `GITHUB_WORKSPACE`, `GITHUB_EVENT_PATH`, ...) — path-pointing or
///    workflow-state values that would leak the GH Actions runner's
///    on-host directories into the supposedly hermetic child.
///
/// Check order: explicit deny-list → ACTIONS_* / RUNNER_TOKEN →
/// rustflags-family sweep (`/Brepro`-precedence guard) → credential suffix
/// sweep → GH/RUNNER namespace hermeticity gate.
#[cfg(windows)]
fn windows_env_should_drop(key: &str) -> bool {
    if WINDOWS_ENV_DENYLIST
        .iter()
        .any(|d| d.eq_ignore_ascii_case(key))
    {
        return true;
    }
    if key.starts_with("ACTIONS_") || key.eq_ignore_ascii_case("RUNNER_TOKEN") {
        return true;
    }
    // Drop every inherited rustflags-family var. The harness builds its own
    // authoritative global RUSTFLAGS carrying `/Brepro` (the flag that makes
    // the PE COFF TimeDateStamp a content hash instead of wall-clock) for an
    // all-msvc build. Cargo picks ONE rustflags source, first-present-wins
    // with NO merge, and CARGO_ENCODED_RUSTFLAGS sits at the top of that
    // order — so a host-supplied one (Cargo exports it into the `cargo
    // run`-launched anodizer process) would silently out-precedence the
    // harness's `/Brepro` injection, yielding a non-reproducible binary. A
    // host-supplied CARGO_TARGET_<triple>_RUSTFLAGS is dropped too: it sits
    // below the global level and would never be read, but stripping it keeps
    // the child env free of a var that could confuse a build invoked with an
    // explicit `--target`.
    if key.eq_ignore_ascii_case("CARGO_ENCODED_RUSTFLAGS")
        || key.eq_ignore_ascii_case("RUSTFLAGS")
        || key.eq_ignore_ascii_case("CARGO_BUILD_RUSTFLAGS")
    {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    if lower.starts_with("cargo_target_") && lower.ends_with("_rustflags") {
        return true;
    }
    // Compile-cache wrapper + its config namespace. A determinism probe must
    // build from clean: a cache can serve a non-reproducible cached object
    // (spurious .text drift) and cold-start-fails when its backend creds are
    // stripped by this hermetic env. The empty RUSTC_WRAPPER insert is the
    // authoritative override; this keeps the passthrough from re-adding
    // either wrapper.
    if key.eq_ignore_ascii_case("RUSTC_WRAPPER")
        || key.eq_ignore_ascii_case("RUSTC_WORKSPACE_WRAPPER")
        || lower.starts_with("sccache_")
    {
        return true;
    }
    for suffix in [
        "_token",
        "_key",
        "_secret",
        "_password",
        "_passphrase",
        "_credentials",
    ] {
        if lower.ends_with(suffix) {
            return true;
        }
    }
    if key.starts_with("GITHUB_") || key.starts_with("RUNNER_") {
        let in_allowlist = HARNESS_ENV_ALLOWLIST
            .iter()
            .any(|a| a.eq_ignore_ascii_case(key));
        if !in_allowlist {
            return true;
        }
    }
    false
}

/// Inputs for [`build_subprocess_env`]. Bundled so the function signature
/// doesn't grow another positional argument for every new isolated-path
/// knob.
pub(crate) struct BuildSubprocessEnv<'a> {
    pub cargo_home: &'a Path,
    pub cargo_target: &'a Path,
    pub tmpdir: &'a Path,
    pub home_dir: &'a Path,
    pub sde: i64,
    /// Absolute path to the per-run worktree root. Used to inject
    /// `RUSTFLAGS=--remap-path-prefix=<worktree>=/anodizer` into the child
    /// build subprocess so two harness runs (at different worktree paths)
    /// produce a byte-identical anodizer binary.
    pub worktree: &'a Path,
    /// Resolved per-shard build targets — the `--targets <csv>` list handed
    /// to the child `anodizer release --snapshot` (empty = host-only build,
    /// no explicit `--target`).
    ///
    /// Gates the MSVC determinism-flag merge into the GLOBAL `RUSTFLAGS`
    /// deterministically rather than relying solely on the fallible
    /// `host_is_windows_msvc` `rustc -vV` probe: when every target is
    /// windows-msvc, the `/Brepro` / strip flags MUST enter the global
    /// `RUSTFLAGS` (the per-target `CARGO_TARGET_<triple>_RUSTFLAGS` is
    /// out-precedenced by the global one the harness always sets for
    /// `--remap-path-prefix`, so it never takes effect). `all` (not `any`)
    /// because `/Brepro` is link.exe-only and errors on lld/ld — it may only
    /// enter the shared global flags when no non-msvc target is in the build.
    pub targets: &'a [String],
    /// Ephemeral signing keys for the sign stage. `None` skips the
    /// keying env-var block (caller is opting out of sign-stage
    /// validation). When `Some`, the harness exports `COSIGN_KEY` /
    /// `COSIGN_PASSWORD` / `GNUPGHOME` / `GPG_FINGERPRINT` / `GPG_TTY` /
    /// `GPG_KEY_PATH` into the child env.
    /// (`ANODIZER_IN_DETERMINISM_HARNESS=1` is exported for every child,
    /// keys or not.)
    pub signing_keys: Option<&'a EphemeralSigningKeys>,
}

/// PATH for harness children — inherits the host's PATH verbatim on
/// every platform.
///
/// The harness's hermeticity goal is to isolate cargo/build outputs
/// from the host's CARGO_HOME and HOME (so two runs of the same commit
/// don't share warm caches), NOT to tighten the binary-search path.
/// Two runs from the same host process see identical host PATH, so
/// determinism is preserved.
///
/// `env` is the injectable host-env source — production routes through
/// [`ProcessEnvSource`]; tests inject a closed `MapEnvSource` so they
/// drive the read without process-env mutation.
pub(super) fn allow_listed_path_with_env(env: &dyn EnvSource) -> String {
    env.var("PATH").unwrap_or_default()
}

/// Process-env convenience wrapper over [`allow_listed_path_with_env`].
///
/// Kept for symmetry with [`build_subprocess_env`] — the harness
/// orchestrator drives PATH through [`build_subprocess_env_with_env`]'s
/// allow-list re-population, never via this helper directly.
#[allow(dead_code)]
pub(super) fn allow_listed_path() -> String {
    allow_listed_path_with_env(&ProcessEnvSource)
}

/// Pure constructor for the child env map, reading host-env values
/// through the injected [`EnvSource`].
///
/// Production wires this with [`ProcessEnvSource`] (which delegates to
/// `std::env::var` / `std::env::vars`) and a runtime
/// [`anodizer_core::determinism::host_is_windows_msvc`] probe via
/// [`build_subprocess_env`]. Tests pass a closed `MapEnvSource` and an
/// explicit `host_is_windows_msvc` to drive every branch — credential leak,
/// identity propagation, Windows namespace gate, the global-RUSTFLAGS MSVC
/// injection — on any host, without mutating process env.
///
/// `host_is_windows_msvc` is the injected host-OS decision: when `true`, the
/// global RUSTFLAGS gains the [`MSVC_DETERMINISM_RUSTFLAGS`] set so the
/// host (`--target`-less) build is reproducible. It is a parameter so a
/// cross-built harness binary keys off the OS it RUNS on; a `cfg!(windows)`
/// check would key off the OS it was BUILT on.
///
/// [`MSVC_DETERMINISM_RUSTFLAGS`]: anodizer_core::determinism::MSVC_DETERMINISM_RUSTFLAGS
pub(crate) fn build_subprocess_env_with_env(
    inputs: &BuildSubprocessEnv<'_>,
    host_env: &dyn EnvSource,
    host_is_windows_msvc: bool,
) -> HashMap<String, String> {
    let mut env = HashMap::new();
    env.insert(
        "CARGO_HOME".into(),
        inputs.cargo_home.to_string_lossy().into_owned(),
    );
    env.insert(
        "CARGO_TARGET_DIR".into(),
        inputs.cargo_target.to_string_lossy().into_owned(),
    );
    env.insert(
        "TMPDIR".into(),
        inputs.tmpdir.to_string_lossy().into_owned(),
    );
    env.insert(
        "HOME".into(),
        inputs.home_dir.to_string_lossy().into_owned(),
    );

    // Restore docker-buildx builder reachability for the `docker` stage's OCI
    // exporter. The HOME override above hermetically seals the child away from
    // the runner's real `~/.docker`, where the workflow-provisioned
    // `docker-container` builder is recorded (`<DOCKER_CONFIG>/buildx/current`).
    // Without it the child `docker buildx build` falls back to the default
    // `docker` driver, which cannot serve `--output=type=oci`, and the docker
    // stage aborts. Point DOCKER_CONFIG at the runner's real docker config dir
    // so the current builder is found despite the sealed HOME:
    //   - an explicit host DOCKER_CONFIG wins (operator override / non-default
    //     config dir),
    //   - otherwise derive `<real HOME>/.docker` from the host's pre-override
    //     HOME (the GH Actions default location).
    // Reproducibility-neutral: OCI output bytes are fixed by the Dockerfile +
    // build context + SOURCE_DATE_EPOCH / --rewrite-timestamp, never by which
    // builder runs or where its config lives. Safe to set whenever derivable —
    // if no builder is provisioned there, buildx behaves exactly as before
    // (default-driver fallback), so there is no regression on hosts without a
    // `docker-container` builder.
    if let Some(docker_config) = host_env.var("DOCKER_CONFIG").or_else(|| {
        host_env.var("HOME").map(|home| {
            Path::new(&home)
                .join(".docker")
                .to_string_lossy()
                .into_owned()
        })
    }) {
        env.insert("DOCKER_CONFIG".into(), docker_config);
    }

    env.insert("SOURCE_DATE_EPOCH".into(), inputs.sde.to_string());
    env.insert("PATH".into(), allow_listed_path_with_env(host_env));

    // A determinism probe must build from clean with no compile-cache
    // wrapper: a cache can serve a non-reproducible cached object across
    // rebuilds (spurious .text drift) and, when its backend creds are
    // stripped by this hermetic env, fail to cold-start the cache server
    // and abort the build. Empty value = cargo treats the wrapper as unset.
    // Set before BOTH the allow-list and the Windows passthrough loops so
    // neither can reintroduce an inherited host value.
    //
    // RUSTC_WORKSPACE_WRAPPER is left unset instead: cargo 1.100 hashes an
    // empty workspace wrapper into every workspace member's `-C metadata`,
    // so the rebuild's binaries differ from a plain `cargo build`'s. The
    // cleared environment and `windows_env_should_drop` keep a host value
    // out, and the sealed HOME keeps a host cargo config's out.
    env.insert("RUSTC_WRAPPER".into(), String::new());

    // Seal every rebuild offline. The harness warms a shared, lock-pinned
    // `CARGO_HOME` registry cache exactly ONCE per invocation (the retried
    // `cargo fetch --locked` prefetch in `determinism_runner::prefetch_deps`)
    // before this loop runs; from then on no child build may reach the
    // network. This is structural poka-yoke, not a perf tweak: the
    // reproducibility gate must NOT depend on live crates.io reachability on
    // every rebuild. Any `before:`/`after:` hook or stage that shells cargo
    // in the worktree (the man-page hook is merely the first) is now
    // network-sealed by construction — it fails fast offline with a clear
    // error instead of silently flaking on a transient `Could not resolve
    // host: index.crates.io`. Set before BOTH the allow-list and the Windows
    // passthrough loops so neither can reintroduce an inherited host value
    // (a host `CARGO_NET_OFFLINE=false` would otherwise unseal the build).
    env.insert("CARGO_NET_OFFLINE".into(), "true".into());

    // Inject `--remap-path-prefix` so the absolute worktree path doesn't
    // leak into the compiled binary. Rustc embeds the absolute workspace
    // path into every `file!()` / `Location::caller()` expansion (panic
    // location strings, `#[track_caller]` slots, line-tables-only debug
    // info). Two runs at different paths would therefore produce binaries
    // that differ at the byte locations where those strings live.
    //
    // Also remap CARGO_HOME and CARGO_TARGET_DIR for the same reason:
    // registry dependency paths and incremental compilation artifacts
    // can appear in panic strings via inlined helpers from std / proc
    // macros.
    //
    // Appended to any host-supplied RUSTFLAGS rather than overwriting:
    // an operator who set RUSTFLAGS for cross-compile linker flags
    // (e.g. `-C linker=<wrapper>`) would silently lose them otherwise.
    let mut rustflags = host_env.var("RUSTFLAGS").unwrap_or_default();
    let worktree_str = inputs.worktree.to_string_lossy();
    let cargo_home_str = inputs.cargo_home.to_string_lossy();
    let cargo_target_str = inputs.cargo_target.to_string_lossy();
    // RUSTFLAGS is a space-delimited token list with no quoting support.
    // A whitespace-bearing path here would be parsed as multiple args by
    // rustc. Worktree::add already rejects whitespace in the worktree
    // path; cargo_home / cargo_target are defended the same way at this
    // composition site so the constraint is enforced even when the
    // caller bypassed Worktree (e.g. supplying a CARGO_HOME pointing
    // into a system path with embedded spaces).
    for (label, raw) in [
        ("worktree", worktree_str.as_ref()),
        ("cargo_home", cargo_home_str.as_ref()),
        ("cargo_target", cargo_target_str.as_ref()),
    ] {
        if raw.chars().any(char::is_whitespace) {
            panic!(
                "determinism harness {label} path {raw:?} contains whitespace; \
                 RUSTFLAGS has no quoting support and embedded spaces would \
                 misparse --remap-path-prefix. Re-run with a scratch directory \
                 free of whitespace."
            );
        }
    }
    for (from, to) in [
        (worktree_str.as_ref(), "/anodizer"),
        (cargo_home_str.as_ref(), "/cargo"),
        (cargo_target_str.as_ref(), "/target"),
    ] {
        if from.is_empty() {
            continue;
        }
        let flag = format!("--remap-path-prefix={}={}", from, to);
        if !rustflags.is_empty() {
            rustflags.push(' ');
        }
        rustflags.push_str(&flag);
    }
    if !rustflags.is_empty() {
        env.insert("RUSTFLAGS".into(), rustflags.clone());
    }

    // No per-target `CARGO_TARGET_<triple>_RUSTFLAGS` injection here: cargo
    // resolves rustc flags from exactly one source, first-present-wins
    // (`CARGO_ENCODED_RUSTFLAGS` > `RUSTFLAGS` > `target.<triple>.rustflags`
    // / `CARGO_TARGET_<triple>_RUSTFLAGS` > `build.rustflags`). The global
    // `RUSTFLAGS` set just above (always present, for `--remap-path-prefix`)
    // out-precedences the per-target level, so a `CARGO_TARGET_*_RUSTFLAGS`
    // entry here would never be read. The MSVC determinism flags
    // (`anodizer_core::determinism::MSVC_DETERMINISM_RUSTFLAGS`) instead
    // reach the build via two live paths: the `inject_msvc` merge below,
    // which folds them into this same global `RUSTFLAGS` when every
    // resolved target is windows-msvc, and stage-build's
    // `merge_reproducible_rustflags`, which sets a per-invocation RUSTFLAGS
    // (a level-2 value that overrides the inherited global) for the actual
    // pipeline build.

    // When the host running this harness is itself windows-msvc, the host
    // build (e.g. `cargo run --release` invoked by a `before:` hook) ends up at
    // `target/release/anodizer.exe`. Cargo's host build reads global
    // `RUSTFLAGS` (not the per-target `CARGO_TARGET_<HOST>_RUSTFLAGS`, which
    // only applies when `--target=<HOST>` is explicit), so the global set
    // must also carry `/Brepro` or the host .exe drifts at PE offset 0x108.
    //
    // RUNTIME host detection, not `cfg!(windows)`: the harness binary may be
    // built on a different OS than it runs on (and consumers run
    // `anodizer check determinism` locally on Windows from binaries built
    // anywhere). A compile-time check reads the BUILD os, not the RUN os, and
    // would silently skip the injection on a cross-built binary — the exact
    // failure class this guards. The MSVC link.exe flags are only valid on a
    // windows-msvc host, so they must NOT be added on any other host.
    //
    // The KNOWN target set is authoritative over the host probe when a
    // `--target` is requested: `host_is_windows_msvc` comes from a fallible
    // `rustc -vV` spawn that returns `false` on any probe error, and an
    // intermittent false there strips `/Brepro` from the global RUSTFLAGS —
    // yielding a non-reproducible `.exe` even though the build IS a
    // windows-msvc cross. When the resolved targets are all windows-msvc the
    // flags are valid by construction (the linker is link.exe), so gate on
    // the target set, not the probe. `all` (not `any`) keeps `/Brepro` out of
    // the shared global flags when any non-msvc target is present (it errors
    // on lld/ld). Empty targets = host build with no explicit `--target`, so
    // fall back to the host probe.
    let inject_msvc = if inputs.targets.is_empty() {
        host_is_windows_msvc
    } else {
        inputs
            .targets
            .iter()
            .all(|t| anodizer_core::target::is_windows_msvc(t))
    };
    if inject_msvc {
        rustflags = anodizer_core::determinism::merge_msvc_determinism_rustflags(&rustflags);
        env.insert("RUSTFLAGS".into(), rustflags.clone());
    }

    // Set `clang-cl` as the C/C++ compiler for every windows-msvc build
    // target so cc-rs/cmake-driven crates (zstd-sys, ring, aws-lc-sys, …)
    // compile with a deterministic LLVM backend instead of `cl.exe`'s
    // proven register-allocation coin-flip (see
    // `anodizer_core::determinism::msvc_c_toolchain_env`). Per-target,
    // unlike the `/Brepro` RUSTFLAGS merge above: cc-rs resolves the
    // compiler per triple, so a mixed target set still needs the override on
    // just its windows-msvc member(s). Inserted with plain `insert`
    // (before the Windows inherit-everything `or_insert` pass below) so a
    // setting here always wins over an inherited host `CC`/`CXX`.
    for target in inputs.targets {
        for (key, value) in anodizer_core::determinism::msvc_c_toolchain_env(target) {
            env.insert(key, value);
        }
    }
    // Empty `targets` means a host-only build (no explicit `--target`), so
    // the override keys off the running host triple. It reuses the
    // already-injected `host_is_windows_msvc` bool to avoid a redundant probe
    // when the host isn't windows-msvc at all.
    if inputs.targets.is_empty()
        && host_is_windows_msvc
        && let Ok(host_triple) = anodizer_core::partial::detect_host_target()
    {
        for (key, value) in anodizer_core::determinism::msvc_c_toolchain_env(&host_triple) {
            env.insert(key, value);
        }
    }

    // Inherit only the explicit allow-list of identity-only host env so
    // build scripts that conditionally embed git/CI info still work, and
    // no credential-bearing vars (GITHUB_TOKEN, ACTIONS_RUNTIME_TOKEN,
    // etc.) leak into the child.
    for &key in HARNESS_ENV_ALLOWLIST {
        if let Some(v) = host_env.var(key) {
            env.insert(key.into(), v);
        }
    }
    // Where the child's requests go is the parent's: a proxy the operator
    // set, and in a test the guard's recording proxy and loopback hooks.
    for &key in anodizer_core::env_source::NETWORK_ROUTE_VARS
        .iter()
        .chain(anodizer_core::env_source::TEST_HOOK_VARS)
    {
        if let Some(v) = host_env.var(key) {
            env.insert(key.into(), v);
        }
    }
    // Windows env is sprawling; cc-rs / cargo / rustc rely on
    // PROGRAMFILES*, WINDIR, SystemRoot, PROCESSOR_*, USERPROFILE,
    // APPDATA, LOCALAPPDATA, TEMP, TMP, PATHEXT, and the entire MSVC
    // toolchain block. Enumerating each in the allow-list is fragile.
    // Instead: inherit everything from the host env and drop the
    // credential deny-list + suffix sweep + GH/RUNNER hermeticity
    // sweep (see [`windows_env_should_drop`]).
    #[cfg(windows)]
    for (key, value) in host_env.vars() {
        if windows_env_should_drop(&key) {
            continue;
        }
        env.entry(key).or_insert(value);
    }
    // rustup needs RUSTUP_HOME to dispatch a toolchain; on GH Actions
    // runners (and most dev machines) it isn't set in the env — rustup
    // defaults to $HOME/.rustup. Since the child runs with HOME=tmpdir,
    // the default has to be computed from the HOST's HOME (Unix) or
    // USERPROFILE (Windows) and propagated explicitly.
    env.entry("RUSTUP_HOME".into()).or_insert_with(|| {
        let host_home = host_env
            .var("HOME")
            .or_else(|| host_env.var("USERPROFILE"))
            .map(std::path::PathBuf::from)
            .unwrap_or_default();
        host_home.join(".rustup").to_string_lossy().into_owned()
    });
    // Every child runs with CI=true whatever the host set (`false`, `0`,
    // blank, a service name), so build scripts see one sealed CI env and the
    // runs cannot differ by the host's value.
    env.insert("CI".into(), "true".into());

    // Replica children replay the SAME static config the operator's outer
    // invocation just loaded (which already emitted the config-derived
    // warnings — legacy aliases, submitter `required: true`, etc.); letting
    // every child re-emit them duplicates each warning runs× in one console.
    // Those warnings travel via `tracing::warn!`, so cap the child's tracing
    // filter at `error`. StageLogger output (stage progress, runtime
    // warnings) is unaffected — it doesn't route through tracing.
    // `.entry().or_insert()` keeps an operator-supplied RUST_LOG (Windows
    // inherit-everything pass) authoritative for debugging.
    env.entry("RUST_LOG".into())
        .or_insert_with(|| "error".into());

    // Marker for "this release run is a determinism-harness replica".
    // Exposed to user templates as `IsHarness` (see
    // `Context::populate_runtime_vars`) so `if_condition:` blocks can opt
    // stages in/out inside the harness. Set unconditionally — the property
    // holds for every replica child, not only the signing-key runs that
    // historically carried it. Identical across runs, so byte-comparison
    // is unaffected.
    env.insert("ANODIZER_IN_DETERMINISM_HARNESS".into(), "1".into());

    // Redirect LLVM coverage profile output OUTSIDE the worktree so an
    // instrumented anodizer child (built via `cargo llvm-cov`) doesn't
    // drop `default_*.profraw` files into the source tree on process
    // exit. The LLVM coverage runtime defaults to a relative path
    // resolved against the process's CWD, which the harness sets to the
    // worktree root — those .profraw files then get swept up by
    // `cargo package --allow-dirty` (D1 stage) and embedded in the
    // `.crate` tarball. Different PIDs across the two harness runs
    // produce different filenames, so the .crate hashes drift and the
    // byte-stability test fails.
    //
    // The path must be outside the worktree because cargo scans
    // `.det-tmp/` subdirectories that contain files (cargo's
    // auto-exclude is `target/`-shaped, not "anything under
    // `.det-tmp/`"). Falling back to the system temp dir is the simplest
    // host-OS-portable path that avoids polluting the source tree. The
    // `%m` (module signature) + `%p` (PID) substitutions remain so
    // concurrent coverage from multiple subprocesses doesn't collide.
    // Unconditional — non-instrumented binaries ignore the var.
    let llvm_profraw = std::env::temp_dir()
        .join("anodizer-harness-llvm")
        .join("default_%m_%p.profraw");
    env.insert(
        "LLVM_PROFILE_FILE".into(),
        llvm_profraw.to_string_lossy().into_owned(),
    );

    // Inserted last so the harness's ephemeral material wins over any
    // host-leaked credential vars under either the allow-list or the
    // Windows inherit pass.
    if let Some(keys) = inputs.signing_keys {
        env.insert("COSIGN_KEY".into(), keys.cosign_key_contents.clone());
        env.insert("COSIGN_PASSWORD".into(), keys.cosign_password.clone());
        env.insert(
            "GNUPGHOME".into(),
            anodizer_core::harness_signing::path_for_subprocess_env(&keys.gnupg_home),
        );
        env.insert("GPG_FINGERPRINT".into(), keys.gpg_fingerprint.clone());
        env.insert("GPG_TTY".into(), "/dev/null".into());
        env.insert(
            "GPG_KEY_PATH".into(),
            anodizer_core::harness_signing::path_for_subprocess_env(&keys.gpg_key_path),
        );
        // Re-insert the harness's ephemeral apk key path last so it wins over
        // the stripped host `APK_PRIVATE_KEY`; absent when openssl was
        // unavailable, leaving apk unsigned exactly as it built before. nfpm
        // and openssl read it, never gpg, so it takes the drive-letter form.
        if let Some(apk) = &keys.apk_key_path {
            env.insert(
                "APK_PRIVATE_KEY_PATH".into(),
                anodizer_core::harness_signing::path_for_native_tool(apk),
            );
        }
    }

    env
}

/// Process-env convenience wrapper over [`build_subprocess_env_with_env`].
///
/// The harness drives this from a single-threaded orchestrator, so the
/// `std::env::vars()` snapshot inside [`ProcessEnvSource`] is consistent
/// for the lifetime of the call. The host-OS decision is resolved at
/// RUNTIME via [`anodizer_core::determinism::host_is_windows_msvc`]
/// (a `rustc -vV` probe) so it reflects the machine the harness is running
/// on, even for a cross-built binary.
pub(crate) fn build_subprocess_env(inputs: &BuildSubprocessEnv<'_>) -> HashMap<String, String> {
    build_subprocess_env_with_env(
        inputs,
        &ProcessEnvSource,
        anodizer_core::determinism::host_is_windows_msvc(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::env_source::MapEnvSource;

    fn inputs(scratch: &Path) -> BuildSubprocessEnv<'_> {
        BuildSubprocessEnv {
            cargo_home: scratch,
            cargo_target: scratch,
            tmpdir: scratch,
            home_dir: scratch,
            sde: 1_715_000_000,
            worktree: scratch,
            targets: &[],
            signing_keys: None,
        }
    }

    /// Drive `build_subprocess_env_with_env` against a closed `MapEnvSource`
    /// seeded from the supplied `(key, value)` fixtures, with a NON-windows
    /// host (the common case for the env-policy assertions below).
    fn build_with(scratch: &Path, host: &[(&str, &str)]) -> HashMap<String, String> {
        build_with_host(scratch, host, false)
    }

    /// `build_with` with an explicit host-windows-msvc decision so the
    /// global-RUSTFLAGS MSVC injection can be exercised on any host (the
    /// injection point that lets the Windows regression run on Linux CI).
    fn build_with_host(
        scratch: &Path,
        host: &[(&str, &str)],
        host_is_windows_msvc: bool,
    ) -> HashMap<String, String> {
        let mut map = MapEnvSource::new();
        for (k, v) in host {
            map.set(*k, *v);
        }
        build_subprocess_env_with_env(&inputs(scratch), &map, host_is_windows_msvc)
    }

    /// The proxy variables, the transports git may use and the loopback test
    /// hooks reach the rebuild's children, so a run behind a proxy keeps it
    /// and a guarded test's inner run stays guarded.
    #[test]
    fn the_network_route_and_test_hooks_reach_the_rebuild() {
        let scratch = tempfile::tempdir().unwrap();
        let host: Vec<(&str, &str)> = anodizer_core::env_source::NETWORK_ROUTE_VARS
            .iter()
            .chain(anodizer_core::env_source::TEST_HOOK_VARS)
            .map(|k| (*k, "http://127.0.0.1:9"))
            .collect();
        let env = build_with(scratch.path(), &host);
        for (k, v) in &host {
            assert_eq!(env.get(*k).map(String::as_str), Some(*v), "{k}");
        }
        let none = build_with(scratch.path(), &[]);
        assert!(!none.contains_key("HTTPS_PROXY"), "{none:?}");
    }

    #[test]
    fn allow_listed_path_reads_through_env_source() {
        let env = MapEnvSource::new().with("PATH", "/fixture/bin:/usr/bin");
        assert_eq!(allow_listed_path_with_env(&env), "/fixture/bin:/usr/bin");
    }

    /// When the harness's signing keys carry an apk RSA key, the child env
    /// exports `APK_PRIVATE_KEY_PATH` so nfpm's apk packager RSA-signs the
    /// `.apk` — making the determinism gate cover the real signed-apk path.
    #[test]
    fn signing_keys_with_apk_key_export_apk_private_key_path() {
        let scratch = tempfile::tempdir().unwrap();
        let keys = EphemeralSigningKeys::for_test(Some(scratch.path().join("apk-harness.pem")));
        let mut inputs = inputs(scratch.path());
        inputs.signing_keys = Some(&keys);
        let env = build_subprocess_env_with_env(&inputs, &MapEnvSource::new(), false);
        assert!(
            env.contains_key("APK_PRIVATE_KEY_PATH"),
            "APK_PRIVATE_KEY_PATH must be exported when an apk key is present"
        );
    }

    /// Without an apk key (openssl unavailable at provision time), no
    /// `APK_PRIVATE_KEY_PATH` is exported — apk then builds unsigned.
    #[test]
    fn signing_keys_without_apk_key_omit_apk_private_key_path() {
        let scratch = tempfile::tempdir().unwrap();
        let keys = EphemeralSigningKeys::for_test(None);
        let mut inputs = inputs(scratch.path());
        inputs.signing_keys = Some(&keys);
        let env = build_subprocess_env_with_env(&inputs, &MapEnvSource::new(), false);
        assert!(
            !env.contains_key("APK_PRIVATE_KEY_PATH"),
            "APK_PRIVATE_KEY_PATH must be absent when no apk key was provisioned"
        );
    }

    /// Static-config warnings (legacy aliases, submitter `required: true`)
    /// must print once per harness invocation — from the outer process —
    /// not once per replica child. The children's tracing filter is capped
    /// at `error` to enforce that.
    #[test]
    fn harness_env_caps_child_tracing_at_error() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[]);
        assert_eq!(
            env.get("RUST_LOG").map(String::as_str),
            Some("error"),
            "child env must carry RUST_LOG=error so replica builds don't \
             re-emit the outer process's static-config warnings"
        );
    }

    /// `IsHarness` (template var) keys off this marker; it must be set for
    /// EVERY replica child, not only signing-key runs.
    #[test]
    fn harness_env_always_marks_determinism_children() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[]);
        assert_eq!(
            env.get("ANODIZER_IN_DETERMINISM_HARNESS")
                .map(String::as_str),
            Some("1"),
            "harness marker must be present without signing keys"
        );
    }

    /// Every rebuild child must be sealed offline. The harness warms a
    /// shared registry cache once via a retried prefetch before the run
    /// loop; from then on no rebuild may touch the network, so a transient
    /// crates.io/DNS hiccup can never flake a reproducibility run.
    #[test]
    fn harness_env_seals_child_builds_offline() {
        let tmp = tempfile::tempdir().unwrap();
        // Even when the host explicitly opted ONLINE, the seal wins.
        let env = build_with(tmp.path(), &[("CARGO_NET_OFFLINE", "false")]);
        assert_eq!(
            env.get("CARGO_NET_OFFLINE").map(String::as_str),
            Some("true"),
            "child rebuild env must force CARGO_NET_OFFLINE=true regardless \
             of the host value so rebuilds can never reach the network"
        );
    }

    #[test]
    fn harness_env_does_not_leak_github_token() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("GITHUB_TOKEN", "ghp_secret_value")]);
        assert!(
            !env.contains_key("GITHUB_TOKEN"),
            "GITHUB_TOKEN must NOT propagate into the harness subprocess env"
        );
        assert!(
            !env.values().any(|v| v == "ghp_secret_value"),
            "no env entry may carry the token value"
        );
    }

    #[test]
    fn harness_env_does_not_leak_actions_runtime_token() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("ACTIONS_RUNTIME_TOKEN", "actions_secret")]);
        assert!(
            !env.contains_key("ACTIONS_RUNTIME_TOKEN"),
            "ACTIONS_RUNTIME_TOKEN must NOT propagate into the harness subprocess env"
        );
    }

    #[test]
    fn harness_env_does_not_leak_actions_cache_url() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(
            tmp.path(),
            &[("ACTIONS_CACHE_URL", "https://cache.example")],
        );
        assert!(
            !env.contains_key("ACTIONS_CACHE_URL"),
            "ACTIONS_CACHE_URL must NOT propagate (it gives the build a network path)"
        );
    }

    #[test]
    fn harness_env_includes_github_repository_when_set() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("GITHUB_REPOSITORY", "toss45/anodizer")]);
        assert_eq!(
            env.get("GITHUB_REPOSITORY").map(String::as_str),
            Some("toss45/anodizer"),
            "GITHUB_REPOSITORY is identity and must propagate"
        );
    }

    #[test]
    fn harness_env_includes_github_sha_when_set() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("GITHUB_SHA", "deadbeefcafe")]);
        assert_eq!(
            env.get("GITHUB_SHA").map(String::as_str),
            Some("deadbeefcafe"),
            "GITHUB_SHA is identity and must propagate"
        );
    }

    #[test]
    fn harness_env_includes_runner_identity_vars_when_set() {
        let tmp = tempfile::tempdir().unwrap();
        let cases = [
            ("RUNNER_OS", "Linux"),
            ("RUNNER_ARCH", "X64"),
            ("RUNNER_NAME", "self-hosted-1"),
        ];
        let env = build_with(tmp.path(), &cases);
        for (k, v) in cases {
            assert_eq!(
                env.get(k).map(String::as_str),
                Some(v),
                "{k} is identity and must propagate (value `{v}`)"
            );
        }
    }

    /// With no explicit host `DOCKER_CONFIG`, the harness derives it from the
    /// host's pre-override HOME so the HOME-sealed child still finds the
    /// runner-provisioned `docker-container` builder for the OCI exporter.
    #[test]
    fn harness_env_derives_docker_config_from_host_home() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("HOME", "/home/runner")]);
        // Mirror the production `Path::join` so the expectation is
        // separator-portable: `/home/runner/.docker` on Unix,
        // `/home/runner\.docker` on the Windows test shard.
        let expected = std::path::Path::new("/home/runner")
            .join(".docker")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            env.get("DOCKER_CONFIG").map(String::as_str),
            Some(expected.as_str()),
            "DOCKER_CONFIG must derive from the real host HOME, not the sealed child HOME"
        );
    }

    /// An explicit host `DOCKER_CONFIG` (operator override / non-default config
    /// dir) wins over the HOME-derived default.
    #[test]
    fn harness_env_passes_through_explicit_docker_config() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(
            tmp.path(),
            &[
                ("HOME", "/home/runner"),
                ("DOCKER_CONFIG", "/custom/docker"),
            ],
        );
        assert_eq!(
            env.get("DOCKER_CONFIG").map(String::as_str),
            Some("/custom/docker"),
            "explicit host DOCKER_CONFIG must pass through, overriding the HOME-derived default"
        );
    }

    /// With neither host HOME nor host `DOCKER_CONFIG` there is nothing to
    /// derive from, so the child carries no `DOCKER_CONFIG` (no empty-string
    /// default that would mis-point buildx).
    #[test]
    fn harness_env_omits_docker_config_when_underivable() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[]);
        assert!(
            !env.contains_key("DOCKER_CONFIG"),
            "DOCKER_CONFIG must be absent when neither HOME nor DOCKER_CONFIG is set on the host"
        );
    }

    #[test]
    fn harness_env_omits_unset_github_vars() {
        let tmp = tempfile::tempdir().unwrap();
        let all_identity = [
            "GITHUB_REPOSITORY",
            "GITHUB_SHA",
            "GITHUB_REF",
            "GITHUB_REF_NAME",
            "GITHUB_RUN_ID",
            "GITHUB_RUN_NUMBER",
            "GITHUB_WORKFLOW",
            "GITHUB_ACTOR",
        ];
        let env = build_with(tmp.path(), &[]);
        for k in all_identity {
            assert!(
                !env.contains_key(k),
                "unset host var `{k}` must not appear in env (no empty-string default)"
            );
        }
    }

    #[test]
    fn harness_env_does_not_leak_runner_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("RUNNER_TEMP", "/some/host/tmpdir")]);
        assert!(
            !env.contains_key("RUNNER_TEMP"),
            "RUNNER_TEMP must NOT propagate — harness owns TMPDIR"
        );
    }

    /// A determinism probe must build with NO compile-cache wrapper. The
    /// Windows passthrough historically leaked `RUSTC_WRAPPER=sccache` into
    /// the hermetic child, which then cold-start-failed (creds stripped) and
    /// aborted the build. `RUSTC_WRAPPER` is set empty (cargo treats an empty
    /// wrapper as unset) and `RUSTC_WORKSPACE_WRAPPER` is left out (cargo
    /// 1.100 hashes an empty one into the crate metadata), whatever the host
    /// env supplies.
    #[test]
    fn harness_env_neutralizes_compile_cache_wrapper() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(
            tmp.path(),
            &[
                ("RUSTC_WRAPPER", "sccache"),
                ("RUSTC_WORKSPACE_WRAPPER", "sccache"),
                ("SCCACHE_GHA_ENABLED", "true"),
            ],
        );
        assert_eq!(
            env.get("RUSTC_WRAPPER").map(String::as_str),
            Some(""),
            "RUSTC_WRAPPER must be neutralized to empty so cargo runs no compile cache"
        );
        assert_eq!(
            env.get("RUSTC_WORKSPACE_WRAPPER"),
            None,
            "RUSTC_WORKSPACE_WRAPPER must be left unset, empty changes the crate metadata"
        );
    }

    /// Regression: the Windows inherit-everything pass must not let a host
    /// `RUSTC_WRAPPER=sccache` survive. The passthrough loop's
    /// `env.entry(key).or_insert(value)` could only clobber the authoritative
    /// empty if the wrapper keys weren't dropped first — the original
    /// failure was a Windows-only non-reproducible build served from sccache.
    #[test]
    #[cfg(windows)]
    fn harness_env_windows_neutralizes_compile_cache_wrapper() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(
            tmp.path(),
            &[
                ("RUSTC_WRAPPER", "sccache"),
                ("RUSTC_WORKSPACE_WRAPPER", "sccache"),
                ("SCCACHE_GHA_ENABLED", "true"),
                // A normal host var that SHOULD pass through, proving the
                // inherit-everything loop actually ran.
                ("WINDIR", r"C:\Windows"),
            ],
        );
        assert_eq!(
            env.get("RUSTC_WRAPPER").map(String::as_str),
            Some(""),
            "host RUSTC_WRAPPER=sccache must NOT clobber the authoritative empty on Windows"
        );
        assert_eq!(
            env.get("RUSTC_WORKSPACE_WRAPPER"),
            None,
            "host RUSTC_WORKSPACE_WRAPPER=sccache must NOT survive the Windows pass"
        );
        assert!(
            !env.contains_key("SCCACHE_GHA_ENABLED"),
            "sccache_* config namespace must be dropped by the Windows pass"
        );
        assert_eq!(
            env.get("WINDIR").map(String::as_str),
            Some(r"C:\Windows"),
            "non-credential host vars must still inherit, proving the passthrough loop ran"
        );
    }

    /// Direct coverage of the predicate driving the Windows wrapper drop:
    /// case-insensitive name match plus the `sccache_` config-namespace
    /// prefix, with a negative to prove a normal system var is untouched.
    #[test]
    #[cfg(windows)]
    fn windows_env_should_drop_compile_cache_wrapper() {
        for key in [
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "rustc_wrapper",
            "SCCACHE_GHA_ENABLED",
            "sccache_dir",
        ] {
            assert!(
                windows_env_should_drop(key),
                "{key} is a compile-cache wrapper/config var and MUST be dropped"
            );
        }
        assert!(
            !windows_env_should_drop("WINDIR"),
            "WINDIR is a required system var and MUST NOT be dropped"
        );
    }

    #[test]
    fn harness_env_sets_ci_true_when_host_lacks_it() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[]);
        assert_eq!(
            env.get("CI").map(String::as_str),
            Some("true"),
            "harness defaults CI=true when host has no CI var set"
        );
    }

    #[test]
    fn harness_env_sets_ci_true_whatever_the_host_set() {
        let tmp = tempfile::tempdir().unwrap();
        for host in ["", "  ", "false", "0", "true", "woodpecker"] {
            let env = build_with(tmp.path(), &[("CI", host)]);
            assert_eq!(
                env.get("CI").map(String::as_str),
                Some("true"),
                "host CI={host:?}"
            );
        }
    }

    #[test]
    fn harness_env_defaults_rustup_home_from_host_home_when_unset() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("HOME", "/host/home/user")]);
        let rh = env
            .get("RUSTUP_HOME")
            .expect("RUSTUP_HOME must be defaulted when unset")
            .replace('\\', "/");
        assert_eq!(
            rh, "/host/home/user/.rustup",
            "harness must default RUSTUP_HOME to <host HOME>/.rustup"
        );
    }

    #[test]
    fn harness_env_keeps_the_toolchain_the_operator_selected() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(
            tmp.path(),
            &[("HOME", "/host/home/user"), ("RUSTUP_TOOLCHAIN", "1.100.0")],
        );
        assert_eq!(
            env.get("RUSTUP_TOOLCHAIN").map(String::as_str),
            Some("1.100.0"),
            "the rebuilds must use the toolchain the release build uses"
        );
        let unset = build_with(tmp.path(), &[("HOME", "/host/home/user")]);
        assert!(
            !unset.contains_key("RUSTUP_TOOLCHAIN"),
            "no toolchain is invented when the host selects none"
        );
    }

    #[test]
    fn the_determinism_page_names_every_variable_the_harness_keeps() {
        let page =
            anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/determinism.md");
        let row = page
            .lines()
            .find(|l| l.starts_with("| Linux / macOS env |"))
            .expect("the page has the Linux / macOS env row");
        for name in HARNESS_ENV_ALLOWLIST {
            assert!(
                row.contains(&format!("`{name}`")),
                "the Linux / macOS env row of determinism.md does not name `{name}`"
            );
        }
    }

    #[test]
    fn harness_env_rustup_home_explicit_wins_over_default() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(
            tmp.path(),
            &[
                ("HOME", "/host/home/user"),
                ("RUSTUP_HOME", "/operator/override"),
            ],
        );
        assert_eq!(
            env.get("RUSTUP_HOME").map(String::as_str),
            Some("/operator/override"),
            "an explicit host RUSTUP_HOME must take precedence over the synthesized default"
        );
    }

    #[test]
    #[cfg(windows)]
    fn harness_env_windows_inherits_host_system_vars() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("PROGRAMFILES", r"C:\fake\Program Files")]);
        assert_eq!(
            env.get("PROGRAMFILES").map(String::as_str),
            Some(r"C:\fake\Program Files"),
            "Windows pass must inherit non-credential host system vars (PROGRAMFILES is required for cc-rs link.exe discovery)"
        );
    }

    #[test]
    #[cfg(windows)]
    fn harness_env_windows_drops_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let keys = [
            ("GITHUB_TOKEN", "ghp_x"),
            ("CARGO_REGISTRY_TOKEN", "cratesio_y"),
            ("SOMETHING_TOKEN", "z"),
            ("SOMETHING_PASSWORD", "w"),
        ];
        let env = build_with(tmp.path(), &keys);
        for (k, _) in keys {
            assert!(
                !env.contains_key(k),
                "credential-bearing host var `{k}` must NOT propagate on Windows"
            );
        }
        for (_, v) in keys {
            assert!(
                !env.values().any(|got| got == v),
                "credential value `{v}` leaked under a different key"
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn harness_env_windows_drops_actions_workflow_internals() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("ACTIONS_RUNTIME_TOKEN", "actions_x")]);
        assert!(
            !env.contains_key("ACTIONS_RUNTIME_TOKEN"),
            "ACTIONS_* workflow-internal vars must be dropped by the Windows pass"
        );
    }

    #[test]
    #[cfg(windows)]
    fn harness_env_windows_drops_runner_temp_for_hermeticity() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("RUNNER_TEMP", r"C:\fake\temp")]);
        assert!(
            !env.contains_key("RUNNER_TEMP"),
            "RUNNER_TEMP must NOT propagate on Windows — it points at the runner's on-host scratch and the harness owns TMPDIR"
        );
    }

    #[test]
    #[cfg(windows)]
    fn harness_env_windows_drops_runner_workspace_for_hermeticity() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("RUNNER_WORKSPACE", r"C:\fake\workspace")]);
        assert!(
            !env.contains_key("RUNNER_WORKSPACE"),
            "RUNNER_WORKSPACE must NOT propagate on Windows — host workflow state, not identity"
        );
    }

    #[test]
    #[cfg(windows)]
    fn harness_env_windows_drops_github_workspace_for_hermeticity() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("GITHUB_WORKSPACE", r"C:\fake\gh_workspace")]);
        assert!(
            !env.contains_key("GITHUB_WORKSPACE"),
            "GITHUB_WORKSPACE must NOT propagate on Windows — points at the GH-runner-owned checkout, not the hermetic worktree"
        );
    }

    #[test]
    fn harness_env_injects_remap_path_prefix_for_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[]);
        let rf = env
            .get("RUSTFLAGS")
            .expect("RUSTFLAGS must be injected so worktree paths don't leak into the binary");
        let needle = format!(
            "--remap-path-prefix={}=/anodizer",
            tmp.path().to_string_lossy()
        );
        assert!(
            rf.contains(&needle),
            "RUSTFLAGS must remap the worktree path. got={rf}, expected substring={needle}"
        );
        assert!(
            rf.contains("=/cargo"),
            "CARGO_HOME must be remapped to /cargo"
        );
        assert!(
            rf.contains("=/target"),
            "CARGO_TARGET_DIR must be remapped to /target"
        );
    }

    #[test]
    fn harness_env_preserves_host_rustflags() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(
            tmp.path(),
            &[("RUSTFLAGS", "-C linker=link.exe -C link-arg=/DEBUG")],
        );
        let rf = env.get("RUSTFLAGS").unwrap();
        assert!(
            rf.contains("-C linker=link.exe"),
            "host RUSTFLAGS must survive the harness append. got={rf}"
        );
        assert!(
            rf.contains("--remap-path-prefix="),
            "remap-path-prefix must be appended even when host RUSTFLAGS is set. got={rf}"
        );
    }

    /// Regression: cargo resolves rustc flags from exactly one
    /// first-present-wins source (`CARGO_ENCODED_RUSTFLAGS` > `RUSTFLAGS` >
    /// `CARGO_TARGET_<triple>_RUSTFLAGS` > `CARGO_BUILD_RUSTFLAGS`), with no
    /// merge across levels. The harness always sets a global `RUSTFLAGS`
    /// (for `--remap-path-prefix`), so a `CARGO_TARGET_<triple>_RUSTFLAGS`
    /// entry would sit at a level cargo never reaches — it must never be
    /// emitted. For an all-msvc target set, `-C link-arg=/Brepro` (the flag
    /// that makes the PE COFF `TimeDateStamp` a content hash instead of
    /// wall-clock, so two harness runs produce a byte-identical
    /// `anodizer.exe`) instead reaches the build via the global `RUSTFLAGS`
    /// merge.
    #[test]
    fn harness_env_carries_msvc_flags_via_global_rustflags_not_per_target() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = vec![
            "x86_64-pc-windows-msvc".to_string(),
            "aarch64-pc-windows-msvc".to_string(),
        ];
        let mut inputs = inputs(tmp.path());
        inputs.targets = &targets;
        let env = build_subprocess_env_with_env(&inputs, &MapEnvSource::new(), false);

        let rf = env
            .get("RUSTFLAGS")
            .expect("global RUSTFLAGS must be set when every resolved target is windows-msvc");
        for needle in ["-C link-arg=/Brepro", "-C link-arg=/DEBUG:NONE"] {
            assert!(
                rf.contains(needle),
                "global RUSTFLAGS must carry `{needle}` for an all-msvc target set. got={rf}"
            );
        }
        assert!(
            rf.contains("--remap-path-prefix="),
            "global RUSTFLAGS must also carry --remap-path-prefix. got={rf}"
        );

        // Neither msvc nor non-msvc triples ever get a per-target entry —
        // the loop that used to build these keys is gone.
        for triple_env in [
            "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS",
            "CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
            "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS",
        ] {
            assert!(
                !env.contains_key(triple_env),
                "{triple_env} must never be injected — the always-present global \
                 RUSTFLAGS out-precedences it, so it would be dead. got keys={:?}",
                env.keys().collect::<Vec<_>>()
            );
        }
    }

    /// Regression (the v0.11.3 PE TimeDateStamp drift): when the host is
    /// windows-msvc, global RUSTFLAGS must ALSO carry the MSVC determinism
    /// flags so the host build (e.g. `cargo run --release` invoked by a
    /// `before:` hook, which has no `--target` and therefore reads global
    /// RUSTFLAGS) produces a byte-stable `target/release/anodizer.exe`.
    ///
    /// Linux-runnable: the host-windows decision is INJECTED, not read from
    /// `cfg!(windows)`. The original guard was `#[cfg(windows)]`-gated and
    /// so never ran on Linux CI — which is precisely why the regression
    /// shipped undetected. This now runs on every host.
    #[test]
    fn harness_env_injects_msvc_flags_into_global_rustflags_for_windows_host() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with_host(tmp.path(), &[], true);
        let rf = env.get("RUSTFLAGS").expect(
            "RUSTFLAGS must be set for a windows-msvc host so host builds (no --target) are reproducible",
        );
        for needle in [
            "-C codegen-units=1",
            "-C link-arg=/Brepro",
            "-C link-arg=/OPT:NOICF",
            "-C link-arg=/INCREMENTAL:NO",
            "-C link-arg=/DEBUG:NONE",
            "-C strip=symbols",
        ] {
            assert!(
                rf.contains(needle),
                "global RUSTFLAGS must carry `{needle}` for a windows host. got={rf}"
            );
        }
        assert!(
            rf.contains("--remap-path-prefix="),
            "global RUSTFLAGS must also carry --remap-path-prefix. got={rf}"
        );
        assert_eq!(
            rf.matches("/Brepro").count(),
            1,
            "/Brepro must appear exactly once in global RUSTFLAGS. got={rf}"
        );
    }

    /// Mirror of the above: a NON-windows host must NOT get the
    /// MSVC-linker-only flags injected into global RUSTFLAGS — `/Brepro`
    /// makes lld / ld error, so a Linux/macOS host build would break.
    #[test]
    fn harness_env_omits_global_msvc_flags_for_non_windows_host() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with_host(tmp.path(), &[], false);
        // Global RUSTFLAGS is only set when a base existed (remap rules), and
        // must never carry /Brepro on a non-windows host.
        if let Some(rf) = env.get("RUSTFLAGS") {
            assert!(
                !rf.contains("/Brepro"),
                "non-windows host must NOT carry MSVC-only /Brepro in global RUSTFLAGS. got={rf}"
            );
        }
        assert!(
            !env.contains_key("CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS"),
            "no CARGO_TARGET_<triple>_RUSTFLAGS key is ever injected — cargo's \
             always-present global RUSTFLAGS out-precedences it"
        );
    }

    /// Core regression: when EVERY resolved target is windows-msvc the
    /// global RUSTFLAGS must carry the MSVC determinism flags DESPITE the
    /// host probe returning `false`. The probe (`rustc -vV`) is fallible and
    /// returns `false` on any spawn error; an intermittent false on the
    /// windows-x86_64 shard stripped `/Brepro` from the global RUSTFLAGS and
    /// left an unstripped, non-reproducible `.exe`. Gating on the known
    /// target set makes the injection deterministic.
    #[test]
    fn harness_env_injects_global_msvc_flags_when_targets_all_msvc_despite_false_probe() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = vec!["x86_64-pc-windows-msvc".to_string()];
        let mut inputs = inputs(tmp.path());
        inputs.targets = &targets;
        let env = build_subprocess_env_with_env(&inputs, &MapEnvSource::new(), false);
        let rf = env
            .get("RUSTFLAGS")
            .expect("global RUSTFLAGS must be set when the build is an all-msvc target set");
        for needle in ["-C link-arg=/Brepro", "-C strip=symbols"] {
            assert!(
                rf.contains(needle),
                "all-msvc target set must inject `{needle}` into global RUSTFLAGS \
                 even when the host probe is false. got={rf}"
            );
        }
    }

    /// Complement: a non-msvc target set must NOT inject the MSVC-linker-only
    /// flags into the global RUSTFLAGS even on a false host probe — `/Brepro`
    /// errors on lld/ld, so a linux-gnu build would break.
    #[test]
    fn harness_env_omits_global_msvc_flags_for_non_msvc_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = vec!["x86_64-unknown-linux-gnu".to_string()];
        let mut inputs = inputs(tmp.path());
        inputs.targets = &targets;
        let env = build_subprocess_env_with_env(&inputs, &MapEnvSource::new(), false);
        if let Some(rf) = env.get("RUSTFLAGS") {
            assert!(
                !rf.contains("/Brepro"),
                "a non-msvc target set must NOT carry MSVC-only /Brepro in global RUSTFLAGS. got={rf}"
            );
        }
    }

    /// Mixed target set (msvc + non-msvc) must NOT inject the global MSVC
    /// flags: `/Brepro` is link.exe-only, so `all` (not `any`) keeps it out
    /// of the shared global flags the moment a non-msvc linker is in play.
    #[test]
    fn harness_env_omits_global_msvc_flags_for_mixed_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = vec![
            "x86_64-pc-windows-msvc".to_string(),
            "x86_64-unknown-linux-gnu".to_string(),
        ];
        let mut inputs = inputs(tmp.path());
        inputs.targets = &targets;
        let env = build_subprocess_env_with_env(&inputs, &MapEnvSource::new(), false);
        if let Some(rf) = env.get("RUSTFLAGS") {
            assert!(
                !rf.contains("/Brepro"),
                "a mixed target set must NOT carry MSVC-only /Brepro in global RUSTFLAGS. got={rf}"
            );
        }
    }

    /// A windows-msvc target must set `clang-cl` as `CC`/`CXX` under both the
    /// hyphenated and underscored triple spellings — cc-rs probes both forms
    /// (see `anodizer_core::determinism::msvc_c_toolchain_env`), so a missing
    /// spelling would leave `cl.exe`'s non-deterministic codegen in play for
    /// build scripts that query the other form.
    #[test]
    fn harness_env_pins_clang_cl_for_msvc_target() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = vec!["x86_64-pc-windows-msvc".to_string()];
        let mut inputs = inputs(tmp.path());
        inputs.targets = &targets;
        let env = build_subprocess_env_with_env(&inputs, &MapEnvSource::new(), false);
        for key in [
            "CC_x86_64-pc-windows-msvc",
            "CC_x86_64_pc_windows_msvc",
            "CXX_x86_64-pc-windows-msvc",
            "CXX_x86_64_pc_windows_msvc",
        ] {
            assert_eq!(
                env.get(key).map(String::as_str),
                Some("clang-cl"),
                "expected {key}=clang-cl in child env, got={env:?}"
            );
        }
    }

    /// A non-msvc target must not carry any `CC_`/`CXX_` override — the harness
    /// must not force clang-cl on a linux-gnu or darwin build.
    #[test]
    fn harness_env_omits_clang_cl_for_non_msvc_target() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = vec!["x86_64-unknown-linux-gnu".to_string()];
        let mut inputs = inputs(tmp.path());
        inputs.targets = &targets;
        let env = build_subprocess_env_with_env(&inputs, &MapEnvSource::new(), false);
        assert!(
            !env.keys()
                .any(|k| k.starts_with("CC_") || k.starts_with("CXX_")),
            "non-msvc target must not carry a CC_/CXX_ override. got={env:?}"
        );
    }

    /// A mixed target set must still set clang-cl for its windows-msvc
    /// member — unlike the global-RUSTFLAGS `/Brepro` merge (gated `all`),
    /// the CC/CXX override is per-triple, so the non-msvc sibling target must
    /// not suppress it.
    #[test]
    fn harness_env_pins_clang_cl_for_msvc_member_of_mixed_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = vec![
            "aarch64-pc-windows-msvc".to_string(),
            "x86_64-unknown-linux-gnu".to_string(),
        ];
        let mut inputs = inputs(tmp.path());
        inputs.targets = &targets;
        let env = build_subprocess_env_with_env(&inputs, &MapEnvSource::new(), false);
        assert_eq!(
            env.get("CC_aarch64-pc-windows-msvc").map(String::as_str),
            Some("clang-cl")
        );
        assert_eq!(
            env.get("CC_aarch64_pc_windows_msvc").map(String::as_str),
            Some("clang-cl")
        );
    }

    /// Empty `targets` (host-only build) must NOT trigger the CC/CXX override
    /// just because `host_is_windows_msvc` is true when the dev/CI machine
    /// running this test is not itself windows-msvc — the override's host-triple
    /// resolution goes through a real `detect_host_target()` probe, so this
    /// only asserts the false-probe no-op path is safe on every host.
    #[test]
    fn harness_env_omits_clang_cl_for_empty_targets_when_host_not_msvc() {
        let tmp = tempfile::tempdir().unwrap();
        let inputs = inputs(tmp.path());
        let env = build_subprocess_env_with_env(&inputs, &MapEnvSource::new(), false);
        assert!(
            !env.keys()
                .any(|k| k.starts_with("CC_") || k.starts_with("CXX_")),
            "host_is_windows_msvc=false must not set clang-cl. got={env:?}"
        );
    }

    /// Regression: the inherit-everything pass must DROP every rustflags-
    /// family host var. A host `CARGO_ENCODED_RUSTFLAGS` (Cargo exports it
    /// into the `cargo run`-launched anodizer process) out-precedences the
    /// harness's deliberately-injected `/Brepro`, silently dropping it and
    /// producing a non-reproducible binary.
    #[test]
    #[cfg(windows)]
    fn windows_env_should_drop_rustflags_family() {
        for key in [
            "CARGO_ENCODED_RUSTFLAGS",
            "cargo_encoded_rustflags",
            "RUSTFLAGS",
            "CARGO_BUILD_RUSTFLAGS",
            "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS",
            "CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS",
            "cargo_target_x86_64_pc_windows_msvc_rustflags",
        ] {
            assert!(
                windows_env_should_drop(key),
                "{key} is a rustflags-family var that out-precedences /Brepro and MUST be dropped"
            );
        }
        for key in ["CARGO_HOME", "PATH", "CARGO_TARGET_DIR"] {
            assert!(
                !windows_env_should_drop(key),
                "{key} is unrelated to rustflags and MUST NOT be dropped by the rustflags sweep"
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn harness_env_windows_keeps_runner_os_allow_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let env = build_with(tmp.path(), &[("RUNNER_OS", "Windows")]);
        assert_eq!(
            env.get("RUNNER_OS").map(String::as_str),
            Some("Windows"),
            "RUNNER_OS is on the identity allow-list and MUST propagate even though the namespace gate would otherwise drop it"
        );
    }
}
