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
use std::net::{SocketAddr, TcpListener};
use std::ops::{Deref, DerefMut};
use std::process::Command;
use std::sync::{Arc, Mutex};

use crate::env_source::PROXY_VARS;

/// The git transports a guarded run may use: a local path, and http and https,
/// which go through the recording proxy.
pub const GIT_PROTOCOLS: &str = "file:http:https";

/// The base hooks [`Offline::registries_refused`] points at the refusing
/// address.
pub const REGISTRY_HOOKS: [&str; 4] = [
    "ANODIZER_TEST_CRATES_IO_INDEX_BASE",
    "ANODIZER_TEST_CRATES_IO_API_BASE",
    "ANODIZER_TEST_AUR_RPC_BASE",
    "ANODIZER_TEST_SNAP_INFO_BASE",
];

/// The hosts a run may reach directly: the loopback stubs.
pub const LOOPBACK_HOSTS: &str = "127.0.0.1,localhost,::1";

/// A command whose every proxied request is recorded and fails the test on
/// drop. Derefs to the [`Command`] it wraps.
pub struct Offline {
    cmd: Command,
    proxy: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
}

/// A loopback proxy that records the first line of every request it gets
/// and answers `502`.
fn recording_proxy() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the recording proxy");
    let proxy = listener.local_addr().expect("the proxy's address");
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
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
    (proxy, seen)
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
}

/// Puts this test process behind the recording proxy; see [`OfflineProcess`].
pub fn offline_process() -> OfflineProcess {
    let (proxy, seen) = recording_proxy();
    let url = format!("http://{proxy}");
    let mut vars: Vec<super::env::EnvGuard> = PROXY_VARS
        .iter()
        // not-path: each name is one of PROXY_VARS
        .map(|var| super::env::EnvGuard::set(var, &url))
        .collect();
    vars.push(super::env::EnvGuard::set("NO_PROXY", LOOPBACK_HOSTS));
    vars.push(super::env::EnvGuard::set("no_proxy", LOOPBACK_HOSTS));
    vars.push(super::env::EnvGuard::set(
        "GIT_ALLOW_PROTOCOL",
        GIT_PROTOCOLS,
    ));
    OfflineProcess { _vars: vars, seen }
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
    let (proxy, seen) = recording_proxy();
    let mut guard = Offline {
        cmd: Command::new(program),
        proxy,
        seen,
    };
    guard.reapply();
    guard
}

impl Offline {
    /// Points the proxy variables at the recording proxy again, after an
    /// `env_clear` or an override.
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
    /// index and API, the AUR RPC, the Snap Store) to an address that
    /// refuses every connect, for a test that stands up no registry of its
    /// own. The hooks are honored only under `ANODIZE_TEST_HARNESS=1`, which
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
        for var in PROXY_VARS {
            assert!(
                vars.contains(&(var.to_string(), format!("http://{proxy}"))),
                "{var}: {vars:?}"
            );
        }
        assert!(vars.contains(&("NO_PROXY".to_string(), LOOPBACK_HOSTS.to_string())));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(guard)));
        let message = result.expect_err("a recorded request fails the test");
        let text = message
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(text.contains("api.github.com:443"), "{text}");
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
