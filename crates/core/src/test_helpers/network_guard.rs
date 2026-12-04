//! A binary run that a test points at a loopback forge reaches nothing else.
//!
//! A test that writes `github_urls.api: http://127.0.0.1:<port>/` proves the
//! run talks to its stub only for the requests that read that field. A
//! request built from another source (a compiled-in default host, the
//! `ANODIZER_GITHUB_API_BASE` fallback, a git remote) still leaves the
//! machine, and a check that ignores its own failure (the release's
//! `/rate_limit` read) reports nothing: the fixture token reached
//! api.github.com that way.
//!
//! [`offline`] builds the command with every proxy variable reqwest, git and
//! curl read pointed at a recording loopback proxy, and loopback hosts left
//! direct. When the command is dropped, any request the proxy saw fails the
//! test with the host it was sent to:
//!
//! ```no_run
//! use anodizer_core::test_helpers::network_guard::offline;
//!
//! let out = offline("anodizer").args(["release", "--snapshot"]).output().unwrap();
//! // the guard is dropped at the end of the statement: a request to any
//! // host outside 127.0.0.1 / localhost has failed the test by now
//! # let _ = out;
//! ```
//!
//! A test that clears the environment calls [`Offline::reapply`] after
//! `env_clear`. git is refused every transport the proxy cannot see (ssh,
//! `git://`) through `GIT_ALLOW_PROTOCOL`. A client that ignores the proxy
//! variables (octocrab's hyper connector) is not seen; its base comes from
//! `github_urls`, else the `ANODIZER_GITHUB_API_BASE` hook, through
//! `github_host::public_index_api_base`, held by
//! `no_production_base_reads_the_github_api_const_past_its_resolver`.
//!
//! A test that stands up no stub of its own sends what it cannot avoid to
//! an address that refuses every connect: [`Offline::github_api_refused`],
//! [`Offline::registries_refused`], [`Offline::git_remotes_refused`]. A
//! stage that retries a refused connect (the release's create) retries
//! until `retry.max_elapsed`, so a test that runs such a stage stands up a
//! stub or skips the stage. `every_binary_a_test_runs_goes_through_the_network_guard`
//! fails a test that runs a workspace binary outside [`offline`].

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::ops::{Deref, DerefMut};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::env_source::PROXY_VARS;

/// The git transports a guarded run may use: a local path, and http and https,
/// which go through the recording proxy.
pub const GIT_PROTOCOLS: &str = "file:http:https";

/// The base hooks [`Offline::registries_refused`] points at the refusing
/// address.
pub const REGISTRY_HOOKS: [&str; 5] = [
    "ANODIZER_TEST_CRATES_IO_INDEX_BASE",
    "ANODIZER_TEST_CRATES_IO_API_BASE",
    "ANODIZER_TEST_CRATES_IO_STATIC_BASE",
    "ANODIZER_TEST_AUR_RPC_BASE",
    "ANODIZER_TEST_SNAP_INFO_BASE",
];

/// The hosts a run may reach directly: the loopback stubs.
pub const LOOPBACK_HOSTS: &str = "127.0.0.1,localhost,::1";

/// The variables that hand a cargo build a compiler wrapper or a cache
/// service, removed from every guarded run (with every `SCCACHE_*`
/// variable): CI names sccache as the rustc wrapper with the GitHub Actions
/// cache as its store, so a binary that builds a crate under the guard
/// would send sccache's cache requests to the recording proxy.
pub const COMPILER_CACHE_VARS: [&str; 9] = [
    "RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    "ACTIONS_CACHE_URL",
    "ACTIONS_CACHE_SERVICE_V2",
    "ACTIONS_RESULTS_URL",
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_RUNTIME_URL",
];

/// Whether `name` is one of [`COMPILER_CACHE_VARS`] or an `SCCACHE_*`
/// variable.
pub fn is_compiler_cache_var(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    // Windows reads its environment in any case.
    let upper = name.to_ascii_uppercase();
    upper.starts_with("SCCACHE_") || COMPILER_CACHE_VARS.contains(&upper.as_str())
}

/// A command whose every proxied request is recorded and fails the test on
/// drop. Derefs to the [`Command`] it wraps.
pub struct Offline {
    cmd: Command,
    proxy: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    _shutdown: ProxyShutdown,
}

/// Closes the recording proxy's listener when the guard holding it drops.
///
/// A test that runs the binary hundreds of times (one guard per run) would
/// otherwise keep one listening socket per run open until the test ends,
/// past macOS's default limit of 256 open files.
struct ProxyShutdown {
    proxy: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Drop for ProxyShutdown {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // The accept loop reads the flag only when a connection arrives.
        let _ = TcpStream::connect(self.proxy);
    }
}

/// A loopback proxy that records the first line of every request it gets
/// and answers `502`, until its [`ProxyShutdown`] drops.
fn recording_proxy() -> (SocketAddr, Arc<Mutex<Vec<String>>>, ProxyShutdown) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the recording proxy");
    let proxy = listener.local_addr().expect("the proxy's address");
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            if stopped.load(Ordering::SeqCst) {
                return;
            }
            let mut line = String::new();
            if let Ok(clone) = stream.try_clone() {
                let _ = BufReader::new(clone).read_line(&mut line);
            }
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(line.trim().to_string());
            let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
        }
    });
    (proxy, seen, ProxyShutdown { proxy, stop })
}

/// The test process itself behind the recording proxy: every proxy
/// variable of this process points at it, the loopback hosts stay direct,
/// and git is refused the transports the proxy cannot see. A reqwest client
/// built while the guard lives, and every child spawned then (git, a fake
/// `gh`), sends a request to any host outside loopback to the proxy, and
/// the guard fails the test on drop naming it.
///
/// The variables are process-wide, so the caller holds
/// [`super::env::env_mutex`] for the guard's life (a
/// [`super::fake_tool::FakeToolDir`] activation holds it).
///
/// ```no_run
/// use anodizer_core::test_helpers::{env::env_mutex, network_guard::offline_process};
///
/// let _lock = env_mutex().lock().unwrap_or_else(|e| e.into_inner());
/// let guard = offline_process();
/// // … publish against a loopback forge …
/// drop(guard); // a request to any other host has failed the test here
/// ```
pub struct OfflineProcess {
    _vars: Vec<super::env::EnvGuard>,
    seen: Arc<Mutex<Vec<String>>>,
    _shutdown: ProxyShutdown,
}

/// Puts this test process behind the recording proxy; see [`OfflineProcess`].
pub fn offline_process() -> OfflineProcess {
    let (proxy, seen, shutdown) = recording_proxy();
    let url = format!("http://{proxy}");
    let settings = PROXY_VARS.iter().map(|var| (*var, url.as_str())).chain([
        ("NO_PROXY", LOOPBACK_HOSTS),
        ("no_proxy", LOOPBACK_HOSTS),
        ("GIT_ALLOW_PROTOCOL", GIT_PROTOCOLS),
    ]);
    let mut vars: Vec<super::env::EnvGuard> = Vec::new();
    let mut guarded: Vec<&str> = Vec::new();
    for (var, value) in settings {
        // Windows reads an environment name in any case, so a second guard
        // over `https_proxy` would record the value the first one set and put
        // it back after the first one restored the original.
        if cfg!(windows) && guarded.iter().any(|g| g.eq_ignore_ascii_case(var)) {
            continue;
        }
        guarded.push(var);
        // not-path: each name is a proxy, no-proxy or git protocol variable
        vars.push(super::env::EnvGuard::set(var, value));
    }
    OfflineProcess {
        _vars: vars,
        seen,
        _shutdown: shutdown,
    }
}

/// [`offline_process`] with [`super::env::env_mutex`] held for its life;
/// the guard is dropped (and checked) before the lock is released.
///
/// For a test that takes no other env lock: a test already holding the
/// mutex, or a [`super::fake_tool::FakeToolDir`] activation, calls
/// [`offline_process`] after it instead, since the mutex is not reentrant.
/// An async test may hold it across `.await`: the test runtime runs no other
/// task that takes the env lock.
///
/// ```no_run
/// let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
/// // … requests against loopback responders …
/// ```
pub struct LockedOfflineProcess {
    offline: OfflineProcess,
    _lock: super::env::EnvLock,
}

/// Takes the env lock, then puts this test process behind the recording
/// proxy; see [`LockedOfflineProcess`].
///
/// The env lock does not nest, so a call on a thread that still holds it
/// panics at once (see [`super::env::env_mutex`]).
pub fn offline_process_locked() -> LockedOfflineProcess {
    let lock = super::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    LockedOfflineProcess {
        offline: offline_process(),
        _lock: lock,
    }
}

impl std::ops::Deref for LockedOfflineProcess {
    type Target = OfflineProcess;
    fn deref(&self) -> &OfflineProcess {
        &self.offline
    }
}

impl OfflineProcess {
    /// The first line of every request the proxy received so far, and
    /// forgets them, so a test that sends one on purpose passes on drop.
    pub fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.seen.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Drop for OfflineProcess {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let seen = self.take_requests();
        assert!(
            seen.is_empty(),
            "the test reached a host outside the loopback stubs: {seen:#?}"
        );
    }
}

/// `program` with the proxy variables pointed at a recording loopback proxy.
pub fn offline(program: impl AsRef<OsStr>) -> Offline {
    let (proxy, seen, shutdown) = recording_proxy();
    let mut guard = Offline {
        cmd: Command::new(program),
        proxy,
        seen,
        _shutdown: shutdown,
    };
    guard.reapply();
    guard
}

impl Offline {
    /// Points the proxy variables at the recording proxy again, and the
    /// console code-page records at the test folder, after an `env_clear`
    /// or an override.
    pub fn reapply(&mut self) -> &mut Command {
        let url = format!("http://{}", self.proxy);
        for var in PROXY_VARS {
            self.cmd.env(var, &url);
        }
        self.cmd.env("NO_PROXY", LOOPBACK_HOSTS);
        self.cmd.env("no_proxy", LOOPBACK_HOSTS);
        // ssh and git:// transports do not read the proxy variables, so git
        // is refused them outright: a fixture's ssh remote fails at once
        // instead of reaching its host unseen.
        self.cmd.env("GIT_ALLOW_PROTOCOL", GIT_PROTOCOLS);
        // Named from this process, so a binary run with another TEMP keeps
        // its console records with the test's, out of the developer's
        // profile.
        self.cmd.env(
            crate::tool_detect::CONSOLE_PAGES_DIR_HOOK,
            crate::tool_detect::test_console_pages_dir(),
        );
        for var in COMPILER_CACHE_VARS {
            self.cmd.env_remove(var);
        }
        for (name, _) in std::env::vars_os() {
            if is_compiler_cache_var(&name) {
                self.cmd.env_remove(name);
            }
        }
        &mut self.cmd
    }

    /// Sends the GitHub REST calls of a run whose config names no
    /// `github_urls` to an address that refuses every connect, through the
    /// `ANODIZER_GITHUB_API_BASE` test hook, for a test that does not
    /// stand up a GitHub of its own.
    pub fn github_api_refused(mut self) -> Self {
        self.cmd.env(
            "ANODIZER_GITHUB_API_BASE",
            format!("http://{}", super::refusing_addr::refusing_addr()),
        );
        self
    }

    /// Sends the registry probes whose bases a test can move (the crates.io
    /// index, API and download host, the AUR RPC, the Snap Store) to an
    /// address that refuses every connect, for a test that stands up no
    /// registry of its own. The hooks are honored only under `ANODIZE_TEST_HARNESS=1`, which
    /// this sets.
    pub fn registries_refused(mut self) -> Self {
        let refused = format!("http://{}", super::refusing_addr::refusing_addr());
        self.cmd.env("ANODIZE_TEST_HARNESS", "1");
        for hook in REGISTRY_HOOKS {
            self.cmd.env(hook, &refused);
        }
        self
    }

    /// Refuses git every transport but a local path, for a test whose
    /// fixture names a real forge as its remote (to take a forge-shaped
    /// branch) and reads or pushes nothing there.
    pub fn git_remotes_refused(mut self) -> Self {
        self.cmd.env("GIT_ALLOW_PROTOCOL", "file");
        self
    }

    /// The first line of every request the proxy received so far.
    pub fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Deref for Offline {
    type Target = Command;
    fn deref(&self) -> &Command {
        &self.cmd
    }
}

impl DerefMut for Offline {
    fn deref_mut(&mut self) -> &mut Command {
        &mut self.cmd
    }
}

impl std::borrow::Borrow<Command> for Offline {
    fn borrow(&self) -> &Command {
        &self.cmd
    }
}

impl std::borrow::BorrowMut<Command> for Offline {
    fn borrow_mut(&mut self) -> &mut Command {
        &mut self.cmd
    }
}

impl Drop for Offline {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let seen = self.requests();
        assert!(
            seen.is_empty(),
            "the run reached a host outside the loopback stubs ({:?}): {seen:#?}",
            self.cmd.get_program()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request sent through the proxy variables is recorded and fails the
    /// test on drop, naming the host.
    #[test]
    fn a_request_off_the_loopback_is_recorded_and_fails_on_drop() {
        let mut guard = offline(env!("CARGO"));
        guard.arg("--version");
        let proxy = guard.proxy;
        // Stand in for a client honouring HTTPS_PROXY.
        let mut stream = std::net::TcpStream::connect(proxy).unwrap();
        stream
            .write_all(b"CONNECT api.github.com:443 HTTP/1.1\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        let _ = BufReader::new(stream).read_line(&mut reply);
        assert_eq!(guard.requests(), ["CONNECT api.github.com:443 HTTP/1.1"]);
        let vars: Vec<_> = guard
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
            .collect();
        // A Windows command keeps one entry per name in any case.
        let set_to = |var: &str, value: &str| {
            vars.iter().any(|(k, v)| {
                (k == var || (cfg!(windows) && k.eq_ignore_ascii_case(var))) && v == value
            })
        };
        for var in PROXY_VARS {
            assert!(set_to(var, &format!("http://{proxy}")), "{var}: {vars:?}");
        }
        assert!(set_to("NO_PROXY", LOOPBACK_HOSTS));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(guard)));
        let message = result.expect_err("a recorded request fails the test");
        let text = message
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(text.contains("api.github.com:443"), "{text}");
    }

    /// The proxy's listener closes when its guard drops, so a test running
    /// the binary hundreds of times keeps no socket per run open.
    #[test]
    fn the_proxy_stops_listening_when_its_guard_drops() {
        let process_proxy: SocketAddr = {
            let _env = crate::test_helpers::env::env_mutex()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let _process = offline_process();
            let url = std::env::var(PROXY_VARS[0]).unwrap();
            url.trim_start_matches("http://").parse().unwrap()
        };
        let command_proxy = offline(env!("CARGO")).proxy;
        for proxy in [command_proxy, process_proxy] {
            let closed = (0..200).any(|_| {
                if std::net::TcpStream::connect(proxy).is_err() {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                false
            });
            assert!(closed, "{proxy} still accepts after its guard dropped");
        }
    }

    /// A reqwest client built while the process guard lives sends a request
    /// to a host outside loopback to the proxy, and a loopback request goes
    /// direct; the variables are put back when the guard drops.
    #[test]
    fn a_request_the_test_process_sends_off_the_loopback_is_recorded() {
        let _lock = crate::test_helpers::env::env_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = std::env::var_os("HTTPS_PROXY");
        let guard = offline_process();
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        let _ = client.get("http://registry.invalid/v1/crates").send();
        let loopback = TcpListener::bind("127.0.0.1:0").unwrap();
        let direct = loopback.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Some(Ok(mut s)) = loopback.incoming().next() {
                let mut line = String::new();
                let _ = BufReader::new(s.try_clone().unwrap()).read_line(&mut line);
                let _ = s.write_all(b"HTTP/1.1 204 No Content\r\n\r\n");
            }
        });
        let local = client.get(format!("http://{direct}/")).send().unwrap();
        assert_eq!(local.status().as_u16(), 204);
        assert_eq!(
            guard.take_requests(),
            ["GET http://registry.invalid/v1/crates HTTP/1.1"]
        );
        let _ = client.get("https://api.github.com/").send();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(guard)));
        let message = result.expect_err("a recorded request fails the test");
        let text = message
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(text.contains("api.github.com:443"), "{text}");
        assert_eq!(std::env::var_os("HTTPS_PROXY"), before);
    }

    /// CI names sccache as the rustc wrapper with the Actions cache as its
    /// store; a cargo build under the guard must not start it, or its cache
    /// requests reach the recording proxy (157 macOS failures).
    #[test]
    #[cfg(unix)]
    #[serial_test::serial(path_env)]
    fn a_guarded_build_runs_no_compiler_wrapper_the_host_names() {
        let tools = crate::test_helpers::fake_tool::FakeToolDir::new();
        tools.tool("sccache").exit(1).install();
        let _path = tools.activate();
        let _vars = [
            ("RUSTC_WRAPPER", "sccache"),
            ("CARGO_BUILD_RUSTC_WRAPPER", "sccache"),
            ("SCCACHE_GHA_ENABLED", "true"),
            ("ACTIONS_RESULTS_URL", "https://results.invalid/"),
            ("ACTIONS_RUNTIME_TOKEN", "fixture"),
        ]
        // not-path: each name is one of the wrapper and cache variables above
        .map(|(k, v)| crate::test_helpers::env::EnvGuard::set(k, v));
        let krate = tempfile::tempdir().unwrap();
        std::fs::write(
            krate.path().join("Cargo.toml"),
            "[package]\nname = \"w\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
        )
        .unwrap();
        std::fs::create_dir(krate.path().join("src")).unwrap();
        std::fs::write(krate.path().join("src/lib.rs"), "").unwrap();

        let mut guard = offline(env!("CARGO"));
        guard
            .args(["build", "--offline", "--quiet", "--target-dir"])
            .arg(krate.path().join("target"))
            .current_dir(krate.path());
        let out = guard.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!tools.was_called("sccache"), "{:?}", tools.calls("sccache"));
        let removed: Vec<_> = guard
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        for var in [
            "RUSTC_WRAPPER",
            "SCCACHE_GHA_ENABLED",
            "ACTIONS_RUNTIME_TOKEN",
        ] {
            assert!(removed.iter().any(|r| r == var), "{var}: {removed:?}");
        }
    }

    #[test]
    fn every_compiler_wrapper_and_cache_variable_is_told_in_any_case() {
        for name in [
            "SCCACHE_GHA_ENABLED",
            "sccache_dir",
            "rustc_wrapper",
            "ACTIONS_CACHE_URL",
        ] {
            assert!(is_compiler_cache_var(OsStr::new(name)), "{name}");
        }
        for name in ["RUSTC", "CARGO_HOME", "HTTPS_PROXY", "ACTIONS"] {
            assert!(!is_compiler_cache_var(OsStr::new(name)), "{name}");
        }
    }

    /// A command dropped with nothing recorded passes, and `reapply` puts the
    /// variables back after `env_clear`.
    #[test]
    fn a_quiet_run_passes_and_the_variables_survive_env_clear() {
        let mut guard = offline(env!("CARGO"));
        guard.env_clear();
        guard.reapply();
        assert!(
            guard
                .get_envs()
                .any(|(k, v)| k == "HTTPS_PROXY" && v.is_some())
        );
        let out = guard.arg("--version").output().unwrap();
        assert!(out.status.success());
    }

    /// git is refused the transports that bypass the proxy, and a fixture
    /// remote on a real forge is refused without a connect.
    #[test]
    fn git_is_refused_ssh_and_a_refused_remote_fails_without_a_connect() {
        let repo = tempfile::tempdir().unwrap();
        crate::test_helpers::git_test_ok(repo.path(), &["init", "-q"]);
        for (url, refused) in [
            (
                "ssh://git@github.invalid/o/r.git",
                "transport 'ssh' not allowed",
            ),
            (
                "git://github.invalid/o/r.git",
                "transport 'git' not allowed",
            ),
        ] {
            let mut guard = offline("git");
            let out = guard
                .current_dir(repo.path())
                .args(["ls-remote", url])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && stderr.contains(refused),
                "{url}: {stderr}"
            );
        }
        let mut guard = offline("git").git_remotes_refused();
        let out = guard
            .current_dir(repo.path())
            .args(["ls-remote", "https://github.com/o/r.git"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && stderr.contains("transport 'https' not allowed"),
            "{stderr}"
        );
        assert!(guard.requests().is_empty());
    }

    /// Every hook the guard sets is one a production body reads.
    #[test]
    fn every_registry_hook_is_read_by_the_code_it_moves() {
        let corpus = crate::test_helpers::test_sources::production_corpus();
        for hook in REGISTRY_HOOKS {
            let quoted = format!("\"{hook}\"");
            assert!(
                corpus.iter().any(|s| s.text.contains(&quoted)),
                "{hook} is read by no production body"
            );
        }
    }

    #[test]
    fn the_github_api_hook_is_sent_to_the_refusing_address() {
        let guard = offline("git").github_api_refused();
        assert!(
            guard
                .get_envs()
                .any(|(k, v)| k == "ANODIZER_GITHUB_API_BASE"
                    && v.is_some_and(|v| v == "http://127.0.0.1:1"))
        );
    }

    /// The places a test runs the binary, each found by its
    /// `env!("CARGO_BIN_EXE_…")`, with whitespace and line breaks squeezed
    /// out, that do not hand it to [`offline`].
    fn unguarded_binary_runs(text: &str) -> usize {
        let squeezed: String = crate::test_helpers::test_sources::without_comments(text)
            .split_whitespace()
            .collect();
        let from_cargo = squeezed
            .match_indices("env!(\"CARGO_BIN_EXE_")
            .filter(|(at, _)| !squeezed[..*at].ends_with("offline("))
            .count();
        // A binary a test builds itself or reads from the target directory
        // (`cargo build --bin anodizer`, `target/debug/anodizer`, a copy
        // named `anodizer`) is spawned with `Command::new` on that path.
        let built = squeezed
            .match_indices("Command::new(")
            .filter(|(at, open)| {
                let rest = &squeezed[at + open.len()..];
                let arg = &rest[..rest.find(')').unwrap_or(rest.len())];
                arg.contains("target/debug")
                    || arg.contains("target/release")
                    || arg.contains("\"anodizer\"")
                    || arg.contains("\"anodizer.exe\"")
            })
            .count();
        let cargo_built = squeezed.matches("\"--bin\",\"anodizer\"").count();
        from_cargo + built + cargo_built
    }

    /// Test sources whose bodies stand up a loopback server or build an HTTP
    /// client in the test process without [`offline_process`], each with the
    /// exact count of such bodies and why no request leaves the machine. A
    /// new body in a listed file raises the count and fails until it calls
    /// [`offline_process`] or the entry is updated with its reason.
    const IN_PROCESS_UNGUARDED: &[(&str, usize, &str)] = &[
        ("cli/tests/integration.rs", 3, BINARY_STUB),
        ("cli/tests/preflight_integration.rs", 48, BINARY_STUB),
        ("cli/tests/release_failure_record.rs", 17, BINARY_STUB),
        ("core/src/http/tests.rs", 1, NO_CONNECTION),
        ("stage-release/src/github/client.rs", 2, PROXYLESS_CLIENT),
        (
            "stage-release/src/github/retry_classify.rs",
            1,
            PROXYLESS_CLIENT,
        ),
        (
            "stage-release/src/github/secondary_rate_limit.rs",
            5,
            PROXYLESS_CLIENT,
        ),
    ];

    /// The stub, or the refusing address, the binary run talks to is set
    /// up in the test process, which sends nothing itself; the binary runs
    /// through `network_guard::offline`.
    const BINARY_STUB: &str = "stands up the loopback stub or names the refusing address a binary run reads; the run goes through network_guard::offline";
    /// octocrab and a hyper connector built by hand ignore the proxy
    /// variables, so the guard would see nothing; the address they dial is
    /// the responder's or the refusing one, written in the test.
    const PROXYLESS_CLIENT: &str = "octocrab or a hand-built hyper connector, which ignores the proxy variables, dials only the responder's or the refusing 127.0.0.1 address";
    /// A client built with `.no_proxy()` and a resolver that refuses every
    /// name never opens a connection.
    const NO_CONNECTION: &str = "the client takes no proxy and a resolver that refuses every name, so it opens no connection";

    /// A loopback forge, a listener (`TcpListener::bind`), a responder
    /// module's spawning function (`spawn_…`) or client builder (`…_client`)
    /// reached through its path or named in a `use` list, a refused connect
    /// (`refusing_addr()`), or an HTTP client built by
    /// reqwest (its `get` shorthand included) or octocrab (its builder, its
    /// default client or the shared instance), a socket (`TcpStream`,
    /// `UdpSocket`), or by a production builder (`http::blocking_client`,
    /// `blocking_client_no_redirect`, `async_client`, a policy's
    /// `.blocking_builder` / `.async_builder`). A responder's constant,
    /// route type, canned response or certificate builds no request, so
    /// naming one is not a use.
    const REACH: &str = concat!(
        r"git_forge::|\bspawn_\w*_listener\s*\(|responder::(?:spawn_\w*|\w*_client)\b",
        r"|responder::\{[^}]*\b(?:spawn_\w*|\w*_client)\b",
        r"|reqwest::(?:blocking::)?Client\b|\bClient::builder\s*\(|\bClientBuilder::new\s*\(",
        r"|\b(?:blocking_client(?:_no_redirect)?|async_client)\s*\(",
        r"|\.\s*(?:blocking|async)_builder\s*\(",
        r"|\brefusing_addr\s*\(|\bTcpListener::bind\s*\(",
        r"|\bClient::new\s*\(|\bTcpStream::connect\w*\s*\(|\bOctocrab::builder\s*\(",
        r"|\breqwest::(?:blocking::)?get\s*\(|\bOctocrab::default\s*\(|\boctocrab::instance\s*\(",
        r"|\bUdpSocket::bind\w*\s*\(",
    );

    /// A responder function that sends or serves requests: the name decides,
    /// as in [`REACH`].
    const SPAWNING_NAME: &str = r"^(?:spawn_\w*|\w*_client)$";

    /// A module whose spawning functions [`SPAWNING_NAME`] picks out.
    const RESPONDER_MODULE: &str = r"^(?:\w*responder|git_forge)$";

    /// What a source's `use` declarations bring into scope from the
    /// responder modules, and the other names it imports.
    #[derive(Default)]
    struct Imports {
        /// Spawning functions, by the name a body calls them.
        spawners: std::collections::BTreeSet<String>,
        /// Spawning functions imported again by `pub use`, which other files
        /// import from this one.
        reexported: std::collections::BTreeSet<String>,
        /// A responder module imported whole (`use …::responder::*;`).
        glob: bool,
        /// The names a responder module or `git_forge` is reached by, each
        /// marked true for `git_forge`, every item of which builds a forge.
        modules: std::collections::BTreeMap<String, bool>,
        /// Every other imported name, matched against the helpers other
        /// files define.
        others: std::collections::BTreeSet<String>,
    }

    /// Each path a `use` tree names, with the name it is bound to:
    /// `a::{b::c, d as e, f::*}` gives `a::b::c` (bound `c`), `a::d` (bound
    /// `e`) and `a::f::*` (bound `*`).
    fn use_paths(tree: &str) -> Vec<(Vec<String>, String)> {
        let spaced = tree
            .replace("::", " :: ")
            .replace('{', " { ")
            .replace('}', " } ")
            .replace(',', " , ");
        let tokens: Vec<&str> = spaced.split_whitespace().collect();
        fn parse(
            tokens: &[&str],
            at: &mut usize,
            prefix: &[String],
            out: &mut Vec<(Vec<String>, String)>,
        ) {
            let mut path = prefix.to_vec();
            while let Some(&token) = tokens.get(*at) {
                *at += 1;
                match token {
                    "::" => {}
                    "{" => {
                        while tokens.get(*at).is_some_and(|t| *t != "}") {
                            parse(tokens, at, &path, out);
                            if tokens.get(*at) == Some(&",") {
                                *at += 1;
                            }
                        }
                        *at += 1;
                        return;
                    }
                    "," | "}" => {
                        *at -= 1;
                        break;
                    }
                    "as" => {
                        let bound = tokens.get(*at).copied().unwrap_or_default();
                        *at += 1;
                        if path.len() > prefix.len() {
                            if path.last().is_some_and(|last| last == "self") {
                                path.pop();
                            }
                            out.push((path, bound.to_string()));
                        }
                        return;
                    }
                    word => path.push(word.to_string()),
                }
            }
            if path.len() > prefix.len()
                && let Some(last) = path.last().cloned()
            {
                let bound = if last == "self" {
                    path.pop();
                    path.last().cloned().unwrap_or_default()
                } else {
                    last
                };
                out.push((path, bound));
            }
        }
        let mut out = Vec::new();
        let mut at = 0;
        while at < tokens.len() {
            parse(&tokens, &mut at, &[], &mut out);
            at += 1;
        }
        out
    }

    /// The names a source's `use` declarations bring in, sorted by what
    /// they reach ([`Imports`]).
    fn imports(code: &str) -> Imports {
        use crate::test_helpers::test_sources::cached_regex;
        let spawning = cached_regex(SPAWNING_NAME);
        let module = cached_regex(RESPONDER_MODULE);
        let mut found = Imports::default();
        for c in
            cached_regex(r"(?:\b(pub)\b(?:\s*\([^)]*\))?\s*)?\buse\s+([^;]+);").captures_iter(code)
        {
            let public = c.get(1).is_some();
            for (path, bound) in use_paths(&c[2]) {
                let Some(last) = path.last() else { continue };
                let parent = path.len().checked_sub(2).map(|i| path[i].as_str());
                let from_responder = parent.is_some_and(|p| module.is_match(p));
                if last == "*" {
                    found.glob |= from_responder;
                } else if from_responder && spawning.is_match(last) {
                    if public {
                        found.reexported.insert(bound.clone());
                    }
                    found.spawners.insert(bound);
                } else if module.is_match(last) {
                    found.modules.insert(bound, last == "git_forge");
                } else {
                    found.others.insert(bound);
                }
            }
        }
        found
    }

    /// One function body of a source's test code.
    struct Body {
        name: String,
        guarded: bool,
        reaches: bool,
        /// The function it reaches through, when it does not reach itself.
        via: Option<String>,
        /// The functions it calls by a bare name.
        calls: std::collections::BTreeSet<String>,
        /// The functions it calls through a module path (`module::name(`).
        path_calls: std::collections::BTreeSet<String>,
    }

    /// Marks every body that calls by its bare name an unguarded reaching
    /// function of the same source as reaching, until nothing changes. A
    /// helper that holds the guard itself covers what it sends, so its
    /// callers are not marked through it.
    fn settle(bodies: &mut [Body]) {
        loop {
            let reaching: std::collections::BTreeSet<String> = bodies
                .iter()
                .filter(|b| b.reaches && !b.guarded)
                .map(|b| b.name.clone())
                .collect();
            let mut moved = false;
            for body in bodies.iter_mut().filter(|b| !b.reaches) {
                if let Some(helper) = body.calls.iter().find(|c| reaching.contains(*c)) {
                    body.via = Some(helper.clone());
                    body.reaches = true;
                    moved = true;
                }
            }
            if !moved {
                return;
            }
        }
    }

    /// A source's test code read for the network guard scan: its function
    /// bodies, each marked as reaching when it reaches a responder or a
    /// client itself or through a function of the same file that does.
    struct SourceScan {
        bodies: Vec<Body>,
        imports: Imports,
    }

    impl SourceScan {
        fn new(path: &std::path::Path, text: &str) -> Self {
            use crate::test_helpers::test_sources::{
                cached_regex, function_bodies, is_test_source_path, production_half,
                without_comments_or_literals,
            };
            let test_code = if is_test_source_path(path) {
                text
            } else {
                &text[production_half(text).len()..]
            };
            let code = without_comments_or_literals(test_code);
            let imports = imports(&code);
            let reach = cached_regex(REACH);
            let spawning = cached_regex(SPAWNING_NAME);
            let call = cached_regex(r"(?:^|[^\w.:])([a-z_]\w*)\s*\(");
            let path_call = cached_regex(r"\b([a-z_]\w*)::([a-z_]\w*)\s*\(");
            let module_use = cached_regex(r"\b([a-z_]\w*)::(\w+)");
            let fn_name = cached_regex(r"\bfn\s+(\w+)");
            let mut bodies: Vec<Body> = function_bodies(&code)
                .iter()
                .map(|body| {
                    let inner = body.find('{').map_or("", |i| &body[i..]);
                    let calls: std::collections::BTreeSet<String> = call
                        .captures_iter(inner)
                        .map(|c| c[1].to_string())
                        .collect();
                    let through_module = module_use.captures_iter(inner).any(|c| {
                        imports
                            .modules
                            .get(&c[1])
                            .is_some_and(|forge| *forge || spawning.is_match(&c[2]))
                    });
                    let reaches = reach.is_match(inner)
                        || through_module
                        || calls.iter().any(|name| {
                            imports.spawners.contains(name)
                                || (imports.glob && spawning.is_match(name))
                        });
                    Body {
                        name: fn_name
                            .captures(body)
                            .map_or_else(String::new, |c| c[1].to_string()),
                        guarded: inner.contains("offline_process(")
                            || inner.contains("offline_process_locked("),
                        reaches,
                        via: None,
                        calls,
                        path_calls: path_call
                            .captures_iter(inner)
                            .map(|c| c[2].to_string())
                            .collect(),
                    }
                })
                .collect();
            settle(&mut bodies);
            SourceScan { bodies, imports }
        }

        fn defines(&self, name: &str) -> bool {
            self.bodies.iter().any(|b| b.name == name)
        }

        /// The functions of this source another file can call to reach a
        /// responder or a client: its unguarded reaching functions and the
        /// spawners it re-exports.
        fn helpers(&self) -> impl Iterator<Item = &String> {
            self.bodies
                .iter()
                .filter(|b| b.reaches && !b.guarded)
                .map(|b| &b.name)
                .chain(&self.imports.reexported)
        }

        /// Marks the bodies that call, through an import or a module path, a
        /// helper another file defines, and returns the helpers called.
        fn reach_through(
            &mut self,
            helpers: &std::collections::BTreeSet<String>,
        ) -> std::collections::BTreeSet<String> {
            let foreign = |name: &String| helpers.contains(name) && !self.defines(name);
            let mut called = std::collections::BTreeSet::new();
            let mut marked = Vec::new();
            for (i, body) in self.bodies.iter().enumerate() {
                let through_import = body
                    .calls
                    .iter()
                    .filter(|c| self.imports.others.contains(*c) && foreign(c));
                let through_path = body.path_calls.iter().filter(|c| foreign(c));
                let hits: Vec<&String> = through_import.chain(through_path).collect();
                if let Some(first) = hits.first() {
                    marked.push((i, (*first).clone()));
                    called.extend(hits.into_iter().cloned());
                }
            }
            for (i, helper) in marked {
                if !self.bodies[i].reaches {
                    self.bodies[i].reaches = true;
                    self.bodies[i].via = Some(helper);
                }
            }
            settle(&mut self.bodies);
            called
        }
    }

    /// For each source, the function bodies of its test code (the whole
    /// file for a test source, else the text after its production half)
    /// that reach a loopback forge, listener or responder, a refused
    /// connect, or build an HTTP client, directly or through a function
    /// that does (of the same file, or of another file it imports or calls
    /// through a module path), and never call [`offline_process`]. A helper
    /// called by another function is not counted itself: its callers are.
    fn unguarded_in_process_requests_in(sources: &[(&std::path::Path, &str)]) -> Vec<Vec<String>> {
        let mut scans: Vec<SourceScan> = sources
            .iter()
            .map(|(path, text)| SourceScan::new(path, text))
            .collect();
        let mut helpers: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut called: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        loop {
            let before = (helpers.len(), called.len());
            for scan in &scans {
                helpers.extend(scan.helpers().cloned());
            }
            for scan in &mut scans {
                called.extend(scan.reach_through(&helpers));
            }
            if (helpers.len(), called.len()) == before {
                break;
            }
        }
        scans
            .iter()
            .map(|scan| {
                scan.bodies
                    .iter()
                    .enumerate()
                    .filter(|(i, body)| {
                        let called_here = scan
                            .bodies
                            .iter()
                            .enumerate()
                            .any(|(j, other)| j != *i && other.calls.contains(&body.name));
                        body.reaches
                            && !body.guarded
                            && !called_here
                            && !called.contains(&body.name)
                    })
                    .map(|(_, body)| match &body.via {
                        Some(helper) => format!("{} (through {helper})", body.name),
                        None => body.name.clone(),
                    })
                    .collect()
            })
            .collect()
    }

    /// [`unguarded_in_process_requests_in`] over one source.
    fn unguarded_in_process_requests(path: &std::path::Path, text: &str) -> usize {
        unguarded_in_process_requests_in(&[(path, text)])[0].len()
    }

    /// Every test body that sends requests from the test process (a
    /// publisher against `git_forge`, a listener, a responder, a reqwest
    /// client) holds [`offline_process`], or its file is listed in
    /// `IN_PROCESS_UNGUARDED` with its exact count and reason.
    #[test]
    fn every_in_process_request_test_holds_the_guard_or_is_listed() {
        let mut found = Vec::new();
        let mut matched = std::collections::BTreeSet::new();
        let sources: Vec<(std::path::PathBuf, String)> =
            crate::test_helpers::test_sources::workspace_sources()
                .into_iter()
                .filter(|path| {
                    !crate::path_util::slash_display(path).contains("/core/src/test_helpers/")
                })
                .filter_map(|path| Some((path.clone(), std::fs::read_to_string(&path).ok()?)))
                .collect();
        let read: Vec<(&std::path::Path, &str)> = sources
            .iter()
            .map(|(path, text)| (path.as_path(), text.as_str()))
            .collect();
        let counts = unguarded_in_process_requests_in(&read);
        for ((path, _), bodies) in read.iter().zip(counts) {
            let shown = crate::path_util::slash_display(path);
            let n = bodies.len();
            let entry = IN_PROCESS_UNGUARDED
                .iter()
                .find(|(suffix, _, _)| shown.ends_with(suffix));
            match entry {
                Some((suffix, count, _)) => {
                    matched.insert(*suffix);
                    if n != *count {
                        found.push(format!("{shown}: {n} (listed {count}): {bodies:?}"));
                    }
                }
                None if n > 0 => found.push(format!("{shown}: {n}: {bodies:?}")),
                None => {}
            }
        }
        let stale: Vec<&str> = IN_PROCESS_UNGUARDED
            .iter()
            .map(|e| e.0)
            .filter(|s| !matched.contains(s))
            .collect();
        assert!(
            found.is_empty(),
            "a test sending requests from its own process without network_guard::offline_process:\n{}",
            found.join("\n")
        );
        assert!(stale.is_empty(), "stale entries: {stale:?}");
    }

    #[test]
    fn an_in_process_request_test_without_the_guard_is_found() {
        let path = std::path::Path::new("crates/x/src/tests.rs");
        for body in [
            "fn t() { let forge = crate::test_helpers::git_forge::GitForge::start(); }",
            "fn t() { let addr = spawn_status_listener(404); }",
            "fn t() { let a = responder::spawn_silent_listener(); }",
            "fn t() { let a = crate::test_helpers::responder::spawn_slow_five_byte_body(H); }",
            "fn t() { use x::scripted_responder::{ScriptedRoute, spawn_scripted_responder}; }",
            "fn t() { let c = reqwest::blocking::Client::new(); }",
            "fn t() { let c = Client::builder().build(); }",
            "fn t() { let c = reqwest::ClientBuilder::new().build(); }",
            "fn t() { let c = anodizer_core::http::blocking_client(UA); }",
            "fn t() { let c = crate::http::blocking_client_no_redirect(UA); }",
            "fn t() { let c = async_client(UA); }",
            "fn t() { let c = UPLOAD_POLICY.blocking_builder(L).build(); }",
            "fn t() { let c = TWO_SECONDS\n    .async_builder(L)\n    .build(); }",
            "fn t() { let a = refusing_addr(); }",
            "fn t() { let l = std::net::TcpListener::bind(\"127.0.0.1:0\"); }",
            "use reqwest::blocking::Client;\nfn t() { let c = Client::new(); }",
            "use reqwest::Client;\nfn t() { let c = Client::new(); }",
            "fn t() { let s = std::net::TcpStream::connect(addr); }",
            "fn t() { let s = TcpStream::connect_timeout(&addr, D); }",
            "fn t() { let s = tokio::net::TcpStream::connect(addr).await; }",
            "fn t() { let o = octocrab::Octocrab::builder().base_uri(B).build(); }",
            "fn t() { let r = reqwest::get(U).await; }",
            "fn t() { let r = reqwest::blocking::get(U); }",
            "fn t() { let o = octocrab::Octocrab::default(); }",
            "fn t() { let o = octocrab::instance(); }",
            "fn t() { let s = std::net::UdpSocket::bind(\"127.0.0.1:0\"); }",
            "fn t() { let s = tokio::net::UdpSocket::bind(A).await; }",
        ] {
            assert_eq!(unguarded_in_process_requests(path, body), 1, "{body}");
            let guarded = body.replacen('{', "{ let _o = offline_process();", 1);
            assert_eq!(
                unguarded_in_process_requests(path, &guarded),
                0,
                "{guarded}"
            );
        }
        // Reading a constant of the responder module, by any path, is not a use.
        for body in [
            "fn t() { let l = responder::SLOW_BODY_READ_LIMIT; }",
            "fn t() { let l = anodizer_core::test_helpers::responder::SLOW_BODY_READ_LIMIT; }",
            "fn t() { use responder::{SLOW_BODY_READ_LIMIT, STALLED_BODY_ENDS_WITHIN}; }",
            "fn t() { let r = responder::canned_http_response(200, \"ok\"); }",
            "fn t() { let r = scripted_responder::ScriptedRoute { method: \"GET\" }; }",
            "fn t() { use x::scripted_responder::{ScriptedRoute, RequestLog}; }",
            "fn t() { let p = https_responder::self_signed_pem(); }",
            "fn t() { let fixture = \"fn f() { let c = reqwest::Client::new(); }\"; }",
        ] {
            assert_eq!(unguarded_in_process_requests(path, body), 0, "{body}");
        }
        for body in [
            "fn t() { let c = https_responder::https_test_client(&pem); }",
            "fn t() { use x::https_responder::{self_signed_pem, spawn_oneshot_https_responder}; }",
        ] {
            assert_eq!(unguarded_in_process_requests(path, body), 1, "{body}");
        }
        // Every public function of the responder modules is read as spawning
        // by its name, or is one of the functions known to build no request,
        // so a new spawner whose name the matcher would miss fails here.
        let name_regex = crate::test_helpers::test_sources::cached_regex(r"(?m)^pub fn (\w+)");
        let spawning = crate::test_helpers::test_sources::cached_regex(SPAWNING_NAME);
        let mut quiet: Vec<&str> = [
            include_str!("responder.rs"),
            include_str!("scripted_responder.rs"),
            include_str!("https_responder.rs"),
            include_str!("git_forge.rs"),
        ]
        .into_iter()
        .flat_map(|src| {
            name_regex
                .captures_iter(src)
                .map(|c| c.get(1).map_or("", |m| m.as_str()))
        })
        .filter(|name| !spawning.is_match(name))
        .collect();
        quiet.sort_unstable();
        assert_eq!(quiet, ["canned_http_response", "self_signed_pem"]);
        // Every spawning function the responder module offers is matched.
        let responder = include_str!("responder.rs");
        let spawners: Vec<&str> =
            crate::test_helpers::test_sources::cached_regex(r"(?m)^pub fn (spawn_\w+)")
                .captures_iter(responder)
                .map(|c| c.get(1).map_or("", |m| m.as_str()))
                .collect();
        assert!(spawners.len() >= 8, "{spawners:?}");
        for name in spawners {
            let call = format!("fn t() {{ let a = responder::{name}(); }}");
            assert_eq!(unguarded_in_process_requests(path, &call), 1, "{call}");
        }
        // A function imported at file level and called by its bare name
        // counts; a constant or a type imported the same way does not, nor
        // a method or a path call that shares the name.
        for (text, want) in [
            (
                "use x::responder::spawn_oneshot_http_responder;\nfn t() { let a = spawn_oneshot_http_responder(R); }",
                1,
            ),
            (
                "use x::scripted_responder::{ScriptedRoute, spawn_scripted_responder};\nfn t() { let a = spawn_scripted_responder (v); }",
                1,
            ),
            (
                "use x::responder::spawn_oneshot_http_responder as serve;\nfn t() { let a = serve(R); }",
                1,
            ),
            (
                "use x::git_forge::spawn_git_forge;\nfn t() { let f = spawn_git_forge(); }",
                1,
            ),
            (
                "use x::https_responder::{\n    spawn_tls,\n};\nfn t() { let f = spawn_tls(); }",
                1,
            ),
            (
                "use x::responder::SLOW_BODY_READ_LIMIT;\nfn t() { let l = SLOW_BODY_READ_LIMIT; }",
                0,
            ),
            (
                "use x::scripted_responder::ScriptedRoute;\nfn t() { let r = ScriptedRoute::get(\"/\"); }",
                0,
            ),
            (
                "use x::responder::canned_http_response;\nfn t() { let r = canned_http_response(200, b); }",
                0,
            ),
            (
                "use x::https_responder::https_test_client as client;\nfn t() { let c = client(&pem); }",
                1,
            ),
            (
                "use x::responder::spawn_x;\nfn t() { s.spawn_x(); other::spawn_x(); }",
                0,
            ),
            ("fn t() { let a = spawn_oneshot_http_responder(R); }", 0),
        ] {
            assert_eq!(unguarded_in_process_requests(path, text), want, "{text}");
        }
        assert_eq!(
            unguarded_in_process_requests(
                path,
                "use x::responder::spawn_x;\nfn t() { let _o = offline_process(); spawn_x(); }"
            ),
            0
        );
        // A helper's own definition is not a use of it.
        assert_eq!(
            unguarded_in_process_requests(path, "fn spawn_status_listener(code: u16) {}"),
            0
        );
        // Every spelling of a use tree that brings a spawner in: a glob, a
        // nested tree, a module alias, a `self` alias.
        for (text, want) in [
            (
                "use anodizer_core::test_helpers::responder::*;\nfn t() { spawn_x(); }",
                1,
            ),
            (
                "use anodizer_core::test_helpers::responder::*;\nfn t() { let l = SLOW_BODY_READ_LIMIT; }",
                0,
            ),
            (
                "use anodizer_core::test_helpers::{responder::spawn_x, env::EnvGuard};\nfn t() { spawn_x(); }",
                1,
            ),
            (
                "use anodizer_core::test_helpers::{responder::{self as r}, env};\nfn t() { r::spawn_x(); }",
                1,
            ),
            (
                "use anodizer_core::test_helpers::responder as r;\nfn t() { r::spawn_x(); }",
                1,
            ),
            (
                "use anodizer_core::test_helpers::responder as r;\nfn t() { let l = r::SLOW_BODY_READ_LIMIT; }",
                0,
            ),
            (
                "use anodizer_core::test_helpers::git_forge as forge;\nfn t() { let f = forge::GitForge::start(); }",
                1,
            ),
        ] {
            assert_eq!(unguarded_in_process_requests(path, text), want, "{text}");
        }
        // A same-file helper that reaches makes each caller reach,
        // transitively; the callers are counted and the helper is not. A
        // helper that holds the guard itself covers its callers.
        let helpers = "fn serve() -> A {\n    responder::spawn_x()\n}\nfn wrap() -> A {\n    serve()\n}\nfn t1() {\n    wrap();\n}\nfn t2() {\n    serve();\n}\n";
        assert_eq!(unguarded_in_process_requests(path, helpers), 2);
        let guarded_helper = "fn serve() -> A {\n    let _o = offline_process();\n    responder::spawn_x()\n}\nfn t1() {\n    serve();\n}\n";
        assert_eq!(unguarded_in_process_requests(path, guarded_helper), 0);
        let one_guarded_caller = "fn serve() -> A {\n    responder::spawn_x()\n}\nfn t1() {\n    let _o = offline_process();\n    serve();\n}\nfn t2() {\n    serve();\n}\n";
        assert_eq!(unguarded_in_process_requests(path, one_guarded_caller), 1);
        // A helper in another file, called through an import or a module
        // path, or a spawner that file re-exports, reaches as well.
        let common = std::path::Path::new("crates/x/tests/common/mod.rs");
        for (helper, caller, want) in [
            (
                "pub fn stub() -> A { responder::spawn_x() }",
                "use common::stub;\nfn t() { stub(); }",
                1,
            ),
            (
                "pub fn stub() -> A { responder::spawn_x() }",
                "fn t() { common::stub(); }",
                1,
            ),
            (
                "pub fn stub() -> A { responder::spawn_x() }",
                "fn t() { let _o = offline_process(); common::stub(); }",
                0,
            ),
            (
                "pub use anodizer_core::test_helpers::responder::spawn_x;",
                "use common::spawn_x;\nfn t() { spawn_x(); }",
                1,
            ),
            (
                "pub fn stub() -> A { let _o = offline_process(); responder::spawn_x() }",
                "use common::stub;\nfn t() { stub(); }",
                0,
            ),
            (
                "pub fn quiet() -> u8 { 1 }",
                "use common::quiet;\nfn t() { quiet(); }",
                0,
            ),
        ] {
            let counts = unguarded_in_process_requests_in(&[(common, helper), (path, caller)]);
            assert_eq!(counts[1].len(), want, "{helper} / {caller}");
            assert!(counts[0].is_empty(), "{helper}: {:?}", counts[0]);
        }
        // Production code before the inline test module is not read.
        let prod = std::path::Path::new("crates/x/src/lib.rs");
        let text = "fn send() { let c = reqwest::Client::new(); }\n#[cfg(test)]\nmod tests {\n    fn t() { let c = reqwest::Client::new(); }\n}\n";
        assert_eq!(unguarded_in_process_requests(prod, text), 1);
    }

    /// Every test that runs a workspace binary runs it through [`offline`],
    /// so a request to a host other than loopback fails the test instead of
    /// leaving the machine.
    #[test]
    fn every_binary_a_test_runs_goes_through_the_network_guard() {
        let mut found = Vec::new();
        let mut guarded = 0;
        for path in crate::test_helpers::test_sources::workspace_sources() {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            guarded += text.matches("offline(").count();
            let n = unguarded_binary_runs(&text);
            if n > 0 {
                found.push(format!("{}: {n}", path.display()));
            }
        }
        assert!(
            found.is_empty(),
            "a binary run outside network_guard::offline can reach the network:\n{}",
            found.join("\n")
        );
        assert!(
            guarded >= 100,
            "the scan reads the guarded runs, found {guarded}"
        );
    }

    /// Every hook the guard sets is one the determinism harness hands its
    /// children, and every variable it sets is a network route variable.
    #[test]
    fn the_harness_passes_every_variable_the_guard_sets() {
        let hooks = crate::env_source::TEST_HOOK_VARS;
        for hook in REGISTRY_HOOKS
            .iter()
            .chain(["ANODIZER_GITHUB_API_BASE", "ANODIZE_TEST_HARNESS"].iter())
        {
            assert!(hooks.contains(hook), "{hook}");
        }
        let routes = crate::env_source::NETWORK_ROUTE_VARS;
        for var in PROXY_VARS
            .iter()
            .chain(["NO_PROXY", "no_proxy", "GIT_ALLOW_PROTOCOL"].iter())
        {
            assert!(routes.contains(var), "{var}");
        }
    }

    #[test]
    fn a_binary_run_outside_the_guard_is_found_in_every_spelling() {
        for (text, want) in [
            ("Command::new(env!(\"CARGO_BIN_EXE_anodizer\"))", 1),
            ("let bin = env!(\"CARGO_BIN_EXE_anodizer\");", 1),
            ("Command::new(env!(\n    \"CARGO_BIN_EXE_anodizer\"\n))", 1),
            ("offline(env!(\"CARGO_BIN_EXE_anodizer\"))", 0),
            (
                "offline(env!(\n        \"CARGO_BIN_EXE_anodizer\"\n    ))",
                0,
            ),
            ("// Command::new(env!(\"CARGO_BIN_EXE_anodizer\"))", 0),
            (concat!("Command::", "new(\"target/debug/anodizer\")"), 1),
            (
                concat!("Command::", "new(root.join(\"target/release/anodizer\"))"),
                1,
            ),
            (concat!("Command::", "new(dir.join(\"anodizer\"))"), 1),
            (concat!("Command::", "new(copy.join(\"anodizer.exe\"))"), 1),
            ("cargo().args([\"build\", \"--bin\", \"anodizer\"])", 1),
            ("offline(dir.join(\"anodizer\"))", 0),
            ("Command::new(\"git\")", 0),
        ] {
            assert_eq!(unguarded_binary_runs(text), want, "{text}");
        }
    }
}
