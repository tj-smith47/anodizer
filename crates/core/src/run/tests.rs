//! Tests for the subprocess exec API: capture and verbose tee behavior across
//! both verbosities, stdin piping, the bounded-wait watchdog and its
//! post-exit drain grace, and the live-subtree registry the external
//! termination handler empties.

use std::process::Command;
use std::time::{Duration, Instant};

use super::exec::*;
use super::process_tree::*;
#[cfg(unix)]
use crate::log::LogLevel;
use crate::log::{StageLogger, Verbosity};

/// `sh -c` wrapper so the tests run a portable shell snippet.
#[cfg(unix)]
fn sh(script: &str) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c").arg(script);
    c
}

/// `cmd /c` wrapper — the Windows analogue of [`sh`] for the Windows-only
/// tests, which need batch syntax (`start /b`, `&`) rather than a POSIX
/// shell snippet.
///
/// It runs in a temporary directory of its own, kept until the wrapper is
/// dropped, so a test that moves the process cwd into a directory it then
/// deletes cannot fail it with "The current directory is invalid".
#[cfg(windows)]
fn cmd_c(script: &str) -> CmdC {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new("cmd");
    cmd.arg("/c").arg(script).current_dir(dir.path());
    CmdC { cmd, _dir: dir }
}

/// A [`cmd_c`] command and the directory it runs in.
#[cfg(windows)]
struct CmdC {
    cmd: Command,
    _dir: tempfile::TempDir,
}

#[cfg(windows)]
impl std::ops::Deref for CmdC {
    type Target = Command;
    fn deref(&self) -> &Command {
        &self.cmd
    }
}

#[cfg(windows)]
impl std::ops::DerefMut for CmdC {
    fn deref_mut(&mut self) -> &mut Command {
        &mut self.cmd
    }
}

/// Count capture records at a given level (the public `LogCapture`
/// API exposes per-level counters for status/warn/error but not for
/// verbose, so derive it from the message snapshot here).
#[cfg(unix)]
fn count_level(cap: &crate::log::LogCapture, level: LogLevel) -> usize {
    cap.all_messages()
        .into_iter()
        .filter(|(lvl, _)| *lvl == level)
        .count()
}

#[test]
#[cfg(unix)]
fn run_checked_success_is_silent_at_default_verbosity() {
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
    let out = run_checked(&mut sh("echo hi"), &log, "echo").expect("echo must succeed");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("hi"),
        "captured stdout must contain the child's output"
    );
    // No status / verbose / error lines on the silent success path.
    assert_eq!(
        cap.status_count(),
        0,
        "default-verbosity success must emit no status lines"
    );
    assert_eq!(
        count_level(&cap, LogLevel::Verbose),
        0,
        "default-verbosity success must emit no verbose lines"
    );
    assert_eq!(cap.error_count(), 0, "success must emit no error lines");
}

#[test]
#[cfg(unix)]
fn run_checked_failure_embeds_child_stderr() {
    let (log, _cap) = StageLogger::with_capture("test", Verbosity::Normal);
    let err = run_checked(&mut sh("echo boom >&2; exit 3"), &log, "boomer")
        .expect_err("non-zero exit must return Err");
    let chain = format!("{err:#}");
    assert!(
        chain.contains("boom"),
        "error must embed the child's stderr; got: {chain}"
    );
    assert!(
        chain.contains("(exit 3)"),
        "error must name the exit code; got: {chain}"
    );
}

#[test]
#[cfg(unix)]
fn run_checked_verbose_emits_stdout_line() {
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    run_checked(&mut sh("echo hi"), &log, "echo").expect("echo must succeed");
    let verbose: Vec<_> = cap
        .all_messages()
        .into_iter()
        .filter(|(lvl, _)| *lvl == LogLevel::Verbose)
        .collect();
    assert!(
        verbose.iter().any(|(_, msg)| msg.contains("hi")),
        "verbose run must record a verbose line containing the child's stdout; got: {verbose:?}"
    );
}

#[test]
#[cfg(unix)]
fn run_checked_verbose_failure_no_double_emit() {
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let _ = run_checked(&mut sh("echo BOOMTOKEN >&2; exit 1"), &log, "boomer")
        .expect_err("non-zero exit must return Err");
    // The tee streams stderr live (one Verbose record); check_output_streamed
    // must NOT re-emit it as an Error record. Exactly one capture record
    // carries the token across the whole capture.
    let hits = cap
        .all_messages()
        .into_iter()
        .filter(|(_, msg)| msg.contains("BOOMTOKEN"))
        .count();
    assert_eq!(
        hits, 1,
        "verbose failure must print its stderr exactly once (no double-emit)"
    );
}

/// A `*_KEY` env value spanning three lines is not a substring of any single
/// line the child prints, so per-line redaction printed it verbatim. The
/// stream redacter holds the partial value until the whole of it has been
/// seen.
#[test]
#[cfg(unix)]
fn tee_stream_never_prints_a_secret_split_across_lines() {
    let pem =
        "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAABBBBCCCC\n-----END OPENSSH PRIVATE KEY-----";
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let log = log.with_env(vec![("SSH_PRIVATE_KEY".to_string(), pem.to_string())]);
    let mut cmd = sh("printf '%s' \"$SSH_PRIVATE_KEY\" >&2");
    cmd.env("SSH_PRIVATE_KEY", pem);
    run_checked(&mut cmd, &log, "leaky").expect("the child must succeed");

    let recorded: String = cap
        .all_messages()
        .into_iter()
        .map(|(_, msg)| msg)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        recorded.contains("$SSH_PRIVATE_KEY"),
        "the streamed secret must be masked by name; got: {recorded:?}"
    );
    for line in pem.lines() {
        assert!(
            !recorded.contains(line),
            "no line of the key body may reach the log, including the header; \
             leaked {line:?} in {recorded:?}"
        );
    }
}

/// A secret whose value carries `\r\n` is masked exactly like its LF sibling.
///
/// The tee normalised the terminator before the redacter saw the bytes, so a
/// CRLF-valued key matched nothing the redacter held and every line of it
/// reached the log.
#[test]
#[cfg(unix)]
fn tee_stream_masks_a_crlf_valued_secret() {
    let pem =
        "-----BEGIN OPENSSH PRIVATE KEY-----\r\nAAAABBBBCCCC\r\n-----END OPENSSH PRIVATE KEY-----";
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let log = log.with_env(vec![("SSH_PRIVATE_KEY".to_string(), pem.to_string())]);
    let mut cmd = sh("printf '%s' \"$SSH_PRIVATE_KEY\" >&2");
    cmd.env("SSH_PRIVATE_KEY", pem);
    run_checked(&mut cmd, &log, "leaky").expect("the child must succeed");

    let recorded: String = cap
        .all_messages()
        .into_iter()
        .map(|(_, msg)| msg)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        recorded.contains("$SSH_PRIVATE_KEY"),
        "the streamed CRLF secret must be masked by name; got: {recorded:?}"
    );
    for line in pem.lines() {
        assert!(
            !recorded.contains(line),
            "no line of the CRLF key body may reach the log, including the header; \
             leaked {line:?} in {recorded:?}"
        );
    }
}

/// With no secrets attached the tee must emit exactly what it emitted before
/// the stream redacter existed: one record per line, terminator stripped.
#[test]
#[cfg(unix)]
fn tee_stream_line_output_is_unchanged_without_secrets() {
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    run_checked(&mut sh("echo one; echo two"), &log, "echoes").expect("the child must succeed");
    let verbose: Vec<String> = cap
        .all_messages()
        .into_iter()
        .filter(|(lvl, _)| *lvl == LogLevel::Verbose)
        .map(|(_, msg)| msg)
        .collect();
    assert_eq!(verbose, vec!["one".to_string(), "two".to_string()]);
}

#[test]
#[cfg(unix)]
fn run_checked_with_stdin_roundtrips() {
    let (log, _cap) = StageLogger::with_capture("test", Verbosity::Normal);
    let out = run_checked_with_stdin(&mut Command::new("cat"), b"piped-in\n", &log, "cat")
        .expect("cat must succeed");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim_end(),
        "piped-in",
        "cat must echo the piped stdin back on stdout"
    );
}

#[test]
#[cfg(unix)]
fn run_checked_with_stdin_verbose_roundtrips() {
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let out = run_checked_with_stdin(&mut Command::new("cat"), b"streamed-in\n", &log, "cat")
        .expect("cat must succeed");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim_end(),
        "streamed-in",
        "verbose stdin path must also round-trip the piped input"
    );
    let verbose: Vec<_> = cap
        .all_messages()
        .into_iter()
        .filter(|(lvl, _)| *lvl == LogLevel::Verbose)
        .collect();
    assert!(
        verbose.iter().any(|(_, msg)| msg.contains("streamed-in")),
        "verbose stdin run must tee the child's stdout; got: {verbose:?}"
    );
}

/// Build a >128 KiB stdin payload distinct from the child's own chatter.
#[cfg(unix)]
fn big_stdin() -> Vec<u8> {
    // ~192 KiB of `A` plus a trailing newline so `head -c` style readers
    // and `cat` both terminate cleanly.
    let mut v = vec![b'A'; 192 * 1024];
    v.push(b'\n');
    v
}

/// A child that reads ALL of a large stdin AND emits a large stdout
/// concurrently. Before the stdin write moved to its own thread this
/// deadlocked: the writer blocked filling the child's stdout pipe buffer
/// (~64 KiB) while the child blocked writing stdout nobody was draining.
/// The test asserts completion (a hang fails the suite by wall-clock) and
/// that BOTH streams were captured whole.
#[test]
#[cfg(unix)]
fn run_checked_with_stdin_large_in_and_out_no_deadlock() {
    let (log, _cap) = StageLogger::with_capture("test", Verbosity::Normal);
    let stdin = big_stdin();
    // `cat` echoes the full stdin to stdout, then 100k extra lines follow
    // so the child's stdout far exceeds one pipe buffer while stdin is
    // still being fed.
    let out = run_checked_with_stdin(
        &mut sh("cat; i=0; while [ $i -lt 100000 ]; do echo line$i; i=$((i+1)); done"),
        &stdin,
        &log,
        "bigcat",
    )
    .expect("large in/out child must complete without hanging");
    // stdout = echoed stdin (192 KiB of A) + the 100k generated lines.
    assert!(
        out.stdout.len() > stdin.len() + 100_000,
        "captured stdout must include the echoed stdin AND the generated lines; \
         got {} bytes",
        out.stdout.len()
    );
    assert!(
        out.stdout.windows(3).any(|w| w == b"AAA"),
        "echoed stdin must be present in captured stdout"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("line99999"),
        "the last generated stdout line must be captured"
    );
}

/// A child that ignores its stdin and sleeps far past the timeout (the
/// `sendmail -t blocked on an unreachable MX` shape) must be KILLED at the
/// deadline, not awaited: the call returns promptly with a retriable
/// timeout error and the child does not outlive it.
// Serialized against the watcher broadcast test: that test SIGTERMs every
// registered tree, and the timeout path registers this child.
#[serial_test::serial(child_tree_registry)]
#[test]
#[cfg(unix)]
fn run_checked_with_stdin_timeout_kills_hung_child() {
    let (log, _cap) = StageLogger::with_capture("test", Verbosity::Normal);
    let start = Instant::now();
    let err = run_checked_with_stdin_timeout(
        // Reads nothing, holds its stdout pipe open, sleeps 30s — a hang.
        &mut sh("sleep 30"),
        b"ignored stdin\n",
        &log,
        "hung",
        Duration::from_millis(200),
    )
    .expect_err("a child outliving the timeout must return Err");
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "timeout must return promptly (killed the child), took {elapsed:?}"
    );
    // The timeout error is retriable so the announce retry profile treats
    // it like a transient blip.
    assert!(
        err.downcast_ref::<crate::retry::Retriable>().is_some(),
        "timeout error must be Retriable; got: {err:#}"
    );
    let chain = format!("{err:#}");
    assert!(
        chain.contains("did not exit") && chain.contains("killed"),
        "timeout error must name the kill; got: {chain}"
    );
}

/// A child that completes well within its timeout takes the normal success
/// path: the timeout never fires and the captured stdout round-trips.
#[serial_test::serial(child_tree_registry)]
#[test]
#[cfg(unix)]
fn run_checked_with_stdin_timeout_fast_child_succeeds() {
    let (log, _cap) = StageLogger::with_capture("test", Verbosity::Normal);
    let out = run_checked_with_stdin_timeout(
        &mut Command::new("cat"),
        b"within-deadline\n",
        &log,
        "cat",
        Duration::from_secs(30),
    )
    .expect("a fast child must succeed under a generous timeout");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim_end(),
        "within-deadline",
        "the fast-path timeout call must still round-trip stdin to stdout"
    );
}

/// `run_capture_timeout` must hand back a NON-zero exit as `Ok(Output)` —
/// not pre-convert it to an `Err` the way `run_checked` does. The snapcraft
/// publish path relies on this to classify a failed `snapcraft upload` as a
/// review-pending success vs. a retriable 5xx from the captured body.
#[serial_test::serial(child_tree_registry)]
#[test]
#[cfg(unix)]
fn run_capture_timeout_returns_nonzero_exit_as_ok_output() {
    let (log, _cap) = StageLogger::with_capture("test", Verbosity::Normal);
    let out = run_capture_timeout(
        &mut sh("echo to-stdout; echo to-stderr >&2; exit 7"),
        &log,
        "classify-me",
        Duration::from_secs(30),
    )
    .expect("a non-zero exit must be Ok(Output), not Err");
    assert_eq!(
        out.status.code(),
        Some(7),
        "the caller must see the real non-zero exit code"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("to-stdout"),
        "stdout must be captured for body classification"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("to-stderr"),
        "stderr must be captured for body classification"
    );
}

/// A hung child (the Snap Store-stall analogue) must be killed at the
/// deadline and return a retriable timeout — never block forever. This is
/// the regression guard for the publish-stage hang.
#[serial_test::serial(child_tree_registry)]
#[test]
#[cfg(unix)]
fn run_capture_timeout_kills_hung_child() {
    let (log, _cap) = StageLogger::with_capture("test", Verbosity::Normal);
    let start = Instant::now();
    let err = run_capture_timeout(
        &mut sh("sleep 30"),
        &log,
        "hung-upload",
        Duration::from_millis(200),
    )
    .expect_err("a child outliving the timeout must return Err");
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "timeout must return promptly (killed the child), took {elapsed:?}"
    );
    assert!(
        crate::retry::is_retriable(err.as_ref()),
        "a deadline kill must classify as retriable so the upload retries within budget; got: {err:#}"
    );
}

/// A child that exits cleanly but leaves a backgrounded grandchild holding
/// the inherited stdout/stderr pipe (the snapcraft → snapd / background
/// uploader shape) must STILL honour the deadline. The direct child's
/// `try_wait` succeeds immediately, but the reader threads can only EOF once
/// the leaked grandchild releases the pipe — without a drain bound they block
/// for the grandchild's full lifetime, blowing past the timeout and only
/// showing up at the global 1h pipeline watchdog (RED past every one-way
/// door). The deadline must reap the whole process group so the readers EOF
/// and the call returns promptly with the child's real (success) status.
#[serial_test::serial(child_tree_registry)]
#[test]
#[cfg(unix)]
fn run_capture_timeout_reaps_grandchild_holding_pipe() {
    let (log, _cap) = StageLogger::with_capture("test", Verbosity::Normal);
    let start = Instant::now();
    // `sleep 60 &` inherits sh's stdout/stderr; sh exits 0 immediately while
    // the backgrounded sleep keeps the pipe write-end open for 60s.
    let out = run_capture_timeout(
        &mut sh("sleep 60 & echo started; exit 0"),
        &log,
        "grandchild-holds-pipe",
        Duration::from_millis(300),
    )
    .expect("a clean child exit must yield Ok(Output), even with a leaked grandchild");
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(20),
        "the drain must be bounded — the leaked grandchild's pipe was reaped \
         at the deadline, not waited out ({elapsed:?})"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the direct child exited 0; reaping a leaked grandchild must not \
         rewrite that into a failure (which would re-publish on retry)"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("started"),
        "output the child wrote before exiting must still be captured"
    );
}

/// Windows analogue of `run_capture_timeout_reaps_grandchild_holding_pipe`.
/// A `cmd /c` that exits 0 immediately but leaves a backgrounded `ping` (the
/// Windows sleep idiom) holding the inherited stdout pipe — the
/// snapcraft → snapd / background-uploader shape on Windows. The direct
/// child's `try_wait` succeeds at once, but the reader threads can only EOF
/// once the leaked grandchild releases the pipe; without the drain bound they
/// block for ping's full ~60s lifetime, blowing past the timeout. On expiry
/// of `POST_EXIT_DRAIN_GRACE`, `wait_or_kill` calls `kill_child_tree`, which
/// on Windows reaps the Job Object the child was enclosed in via
/// `TerminateJobObject` — killing the leaked grandchild by job membership
/// even though the direct child already exited (which `taskkill /T` cannot
/// do: a terminated root is absent from the snapshot its tree traversal needs).
/// That forces EOF so the call returns promptly with the child's real
/// (success) status. `ping` writes a line per second, so its presence in the
/// captured stdout also proves the grandchild genuinely inherited the pipe
/// (otherwise the pipe would close on the child's own exit and the drain reap
/// would never be exercised).
///
/// This is the regression guard for the dead-root `taskkill /T` bug: before
/// the Job Object fix this test waited out the full ~59s.
#[serial_test::serial(child_tree_registry)]
#[test]
#[cfg(windows)]
fn run_capture_timeout_reaps_grandchild_holding_pipe_windows() {
    let (log, _cap) = StageLogger::with_capture("test", Verbosity::Normal);
    let start = Instant::now();
    // `start /b` launches ping as a background grandchild that inherits cmd's
    // stdout handle; cmd exits 0 immediately while ping keeps the pipe
    // write-end open (`ping -n 60 127.0.0.1` ≈ 59s of 1s waits).
    let out = run_capture_timeout(
        &mut cmd_c("start /b ping -n 60 127.0.0.1 & echo started & exit 0"),
        &log,
        "grandchild-holds-pipe",
        Duration::from_millis(300),
    )
    .expect("a clean child exit must yield Ok(Output), even with a leaked grandchild");
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(20),
        "the drain must be bounded — the leaked grandchild's pipe was reaped \
         at the deadline, not waited out ({elapsed:?})"
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the direct child exited 0; reaping a leaked grandchild must not \
         rewrite that into a failure (which would re-publish on retry)"
    );
    let captured = String::from_utf8_lossy(&out.stdout);
    assert!(
        captured.contains("started"),
        "output the child wrote before exiting must still be captured"
    );
    assert!(
        captured.to_ascii_lowercase().contains("ping")
            || captured.to_ascii_lowercase().contains("pinging"),
        "the backgrounded grandchild must genuinely hold the inherited pipe \
         (its ping output should reach the capture); got: {captured:?}"
    );
}

/// The same large-in/large-out child at VERBOSE: the tee path must also
/// drain concurrently with the stdin write (no deadlock) and still capture
/// both streams whole.
#[test]
#[cfg(unix)]
fn run_checked_with_stdin_large_in_and_out_no_deadlock_verbose() {
    let (log, _cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let stdin = big_stdin();
    let out = run_checked_with_stdin(
        &mut sh("cat; i=0; while [ $i -lt 100000 ]; do echo line$i; i=$((i+1)); done"),
        &stdin,
        &log,
        "bigcat",
    )
    .expect("verbose large in/out child must complete without hanging");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("line99999"),
        "verbose path must capture the full stdout"
    );
}

/// The live-child-tree registry add/remove is a plain map: register makes a
/// pid visible to the external-termination watcher; deregister removes it so
/// a recycled pid is never signalled later. Uses a sentinel pid that no real
/// child would own. Serialized against the other registry tests: it mutates
/// the shared registry, so it must not run while a baseline-sensitive test
/// (`err_path_does_not_leak_registered_child_tree`) is sampling the length.
#[serial_test::serial(child_tree_registry)]
#[test]
fn child_tree_registry_add_and_remove() {
    let sentinel = -424_242; // never a real pgid; distinct from any test child
    register_child_tree(ChildTree {
        pid: sentinel,
        #[cfg(windows)]
        job: None,
    });
    assert!(
        live_child_trees()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&sentinel),
        "register must make the tree visible to the watcher"
    );
    deregister_child_tree(sentinel);
    assert!(
        !live_child_trees()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&sentinel),
        "deregister must drop the tree so a recycled pid is never signalled"
    );
}

/// A `capture_inner` that returns `Err` (here: a child that outlives its
/// timeout, taking the watchdog-kill error edge) must still leave the
/// registry at its pre-call baseline. This tests the RAII guard's coverage
/// of the error path — the leak window a manual deregister statement (placed
/// after the reap, before the error returns) would miss. Unix-only: the
/// timeout path relies on process-group kill semantics. Serialized against
/// the watcher test, which broadcasts to every registered tree.
#[cfg(unix)]
#[serial_test::serial(child_tree_registry)]
#[test]
fn err_path_does_not_leak_registered_child_tree() {
    let baseline = live_child_trees()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .len();
    let (log, _cap) = StageLogger::with_capture("test", Verbosity::Normal);
    let err = run_capture_timeout(
        &mut sh("sleep 30"),
        &log,
        "leak-probe",
        Duration::from_millis(50),
    )
    .expect_err("a child that outlives its timeout must return an Err");
    assert!(
        format!("{err:#}").contains("did not exit within"),
        "the error must be the watchdog deadline kill; got: {err:#}"
    );
    assert_eq!(
        live_child_trees()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len(),
        baseline,
        "the RAII guard must deregister the child tree even on the Err path"
    );
}

/// The external-termination watcher's kill routine
/// ([`terminate_all_child_trees`]) must reach a registered, group-isolated
/// child: spawn a real long-lived `sleep` in its own process group, register
/// its pgid, fire the routine, and assert the child is reaped (not orphaned
/// beyond the run — the CI-cancel hang this fix targets). Unix-only: the
/// assertion uses `waitpid`/`kill` semantics.
///
/// Serialized against the timeout tests: `terminate_all_child_trees`
/// broadcasts to EVERY registered tree process-wide (correct production
/// semantics — a real signal kills all children), so it must not run while
/// another test has its own timeout child registered.
#[cfg(unix)]
#[serial_test::serial(child_tree_registry)]
#[test]
fn watcher_kill_reaps_registered_child_tree() {
    // Kill-on-drop guard so an assertion failure before the explicit
    // `wait()` below cannot orphan the 5-minute sleep for the rest of the
    // test session. The explicit reap takes the child back out of the guard.
    struct KillOnDrop(Option<std::process::Child>);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    let mut cmd = Command::new("sleep");
    cmd.arg("300");
    set_own_process_group(&mut cmd); // pgid == child pid
    let child = cmd.spawn().expect("spawn sleep child");
    let pid = child.id() as i32;
    let mut guard = KillOnDrop(Some(child));
    register_child_tree(ChildTree { pid });

    // Fire the watcher's actual kill routine (the same one the signal-watcher
    // thread runs). It group-SIGTERMs every registered tree.
    let killed = terminate_all_child_trees();
    assert!(killed >= 1, "watcher must report it signalled ≥1 tree");

    // Reap so no zombie leaks and confirm the child actually terminated by
    // signal — proving the SIGTERM reached the group, not that the child
    // exited on its own.
    let status = guard
        .0
        .take()
        .expect("child taken once")
        .wait()
        .expect("reap killed child");
    deregister_child_tree(pid);
    use std::os::unix::process::ExitStatusExt as _;
    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "the registered child must die from the watcher's group SIGTERM, not outlive us; got {status:?}"
    );
}

#[test]
#[cfg(unix)]
fn slow_subprocess_heartbeats_fast_subprocess_does_not() {
    use crate::test_helpers::env::{EnvGuard, env_mutex};
    let _lock = env_mutex().lock().unwrap_or_else(|e| e.into_inner());
    // A 40ms cadence over a ~350ms child yields several heartbeats; assert
    // ≥1 so the test is robust to scheduler jitter. The RAII guard restores
    // the prior env even if an assertion below panics.
    {
        let _g = EnvGuard::set(crate::progress::HEARTBEAT_INTERVAL_ENV, "40");
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
        let out = run_checked(&mut sh("sleep 0.35"), &log, "sleep").expect("sleep must succeed");
        assert!(out.status.success());
        assert!(
            cap.heartbeat_count() >= 1,
            "a slow silent child must emit at least one heartbeat; got {}",
            cap.heartbeat_count()
        );
    }

    // The instant half must not race the scheduler: on a loaded box even
    // `true` can take longer than 40ms to spawn and exit, so its cadence is
    // one no process start can reach.
    let _g = EnvGuard::set(crate::progress::HEARTBEAT_INTERVAL_ENV, "5000");
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
    run_checked(&mut sh("true"), &log, "true").expect("true must succeed");
    assert_eq!(
        cap.heartbeat_count(),
        0,
        "an instant child must not emit a heartbeat"
    );
}

/// Every verbose record saying that reading a child's output was stopped.
#[cfg(unix)]
fn drain_cut_off_lines(cap: &crate::log::LogCapture) -> Vec<String> {
    cap.all_messages()
        .into_iter()
        .filter(|(lvl, msg)| *lvl == LogLevel::Verbose && msg.contains("stopped using the pipes"))
        .map(|(_, msg)| msg)
        .collect()
}

/// A child that exits 0 while a backgrounded grandchild still holds its
/// stdout and stderr must not keep the call blocked for the grandchild's whole
/// life. `run_capture` has no timeout, so no watchdog reaps the grandchild:
/// the reader threads are abandoned once `POST_EXIT_DRAIN_WINDOW` has passed
/// since the child exited, and the call returns the child's status with what
/// was captured, saying so at verbose.
#[test]
#[cfg(unix)]
fn a_grandchild_holding_the_pipes_ends_the_drain_after_the_window() {
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let start = Instant::now();
    let out = run_capture(
        &mut sh("sleep 30 & echo started; exit 0"),
        &log,
        "grandchild-holds-pipes",
    )
    .expect("a clean child exit must yield Ok(Output)");
    let elapsed = start.elapsed();
    assert!(
        elapsed >= POST_EXIT_DRAIN_WINDOW
            && elapsed < POST_EXIT_DRAIN_WINDOW + Duration::from_secs(5),
        "the drain must end one window after the child exited, not when the \
         grandchild does ({elapsed:?})"
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "started\n");
    assert_eq!(
        drain_cut_off_lines(&cap),
        vec![format!(
            "stopped using the pipes of grandchild-holds-pipes {}s after it exited: \
             a process it started still holds them",
            POST_EXIT_DRAIN_WINDOW.as_secs()
        )]
    );
}

/// A grandchild that releases the pipes inside the window is waited for: what
/// it wrote after the direct child exited is captured, and no cut-off line is
/// printed.
#[test]
#[cfg(unix)]
fn a_grandchild_that_exits_inside_the_window_keeps_all_output() {
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let out = run_checked(
        &mut sh("(sleep 1; echo late; echo late-err >&2) & echo early; exit 0"),
        &log,
        "short-grandchild",
    )
    .expect("the child must succeed");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "early\nlate\n");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "late-err\n");
    assert!(
        drain_cut_off_lines(&cap).is_empty(),
        "no cut-off line when the pipes closed inside the window"
    );
}

/// The stdin writer is bounded by the same window as the readers. A payload
/// larger than the pipe buffer, fed to a child that exits while a grandchild
/// holds stdin unread, blocks the writer; the call still returns one window
/// after the child exited, with the child's own status.
#[test]
#[cfg(unix)]
fn a_grandchild_holding_stdin_unread_ends_the_write_after_the_window() {
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let payload = vec![b'x'; 1024 * 1024];
    let start = Instant::now();
    let out = run_checked_with_stdin(
        &mut sh("sleep 30 & exit 0"),
        &payload,
        &log,
        "grandchild-holds-stdin",
    )
    .expect("a clean child exit must yield Ok(Output)");
    let elapsed = start.elapsed();
    assert!(
        elapsed >= POST_EXIT_DRAIN_WINDOW
            && elapsed < POST_EXIT_DRAIN_WINDOW + Duration::from_secs(5),
        "the write must end one window after the child exited ({elapsed:?})"
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(drain_cut_off_lines(&cap).len(), 1);
}

/// A child that reads all of a payload larger than the pipe buffer receives
/// every byte: the chunked writer loses nothing.
#[test]
#[cfg(unix)]
fn a_child_reading_a_large_stdin_receives_every_byte() {
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let payload = vec![b'x'; 1024 * 1024];
    let out =
        run_checked_with_stdin(&mut sh("wc -c"), &payload, &log, "count").expect("wc must succeed");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        payload.len().to_string()
    );
    assert!(drain_cut_off_lines(&cap).is_empty());
}

/// Wait up to `limit` for `path` to hold a full line, and return it trimmed.
#[cfg(unix)]
fn wait_for_line(path: &std::path::Path, limit: Duration) -> Option<String> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if let Ok(text) = std::fs::read_to_string(path)
            && text.ends_with('\n')
        {
            return Some(text.trim().to_string());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// After a cut-off the reader threads stop waiting on the pipes and close
/// them promptly: a grandchild that writes one second after the call returned
/// gets a broken pipe on both stdout and stderr, and nothing it wrote is
/// captured or teed.
#[test]
#[cfg(unix)]
fn the_readers_close_the_pipes_promptly_after_a_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    let status_file = dir.path().join("status");
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let script = format!(
        "(trap '' PIPE; sleep {}; echo late; a=$?; echo late-err >&2; b=$?; \
         echo \"$a $b\" > '{}') & echo started; exit 0",
        POST_EXIT_DRAIN_WINDOW.as_secs() + 1,
        status_file.display()
    );
    let out = run_capture(&mut sh(&script), &log, "background-writer").expect("a clean child exit");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "started\n");
    let statuses = wait_for_line(&status_file, Duration::from_secs(5))
        .expect("the grandchild must finish its writes");
    let codes: Vec<&str> = statuses.split(' ').collect();
    assert!(
        codes.len() == 2 && codes.iter().all(|c| *c != "0"),
        "both late writes must fail on a closed pipe, got exit codes {statuses:?}"
    );
    assert!(
        !cap.all_messages().iter().any(|(_, m)| m.contains("late")),
        "nothing written after the cut-off may be printed"
    );
}

/// How many bytes a fresh pipe accepts before a non-blocking write would block.
#[cfg(unix)]
fn pipe_capacity() -> usize {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a two-element array as `pipe` requires; both ends are
    // closed below, and the writes only read from `chunk`.
    unsafe {
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        assert_eq!(
            libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK),
            0
        );
        let chunk = [0u8; 1024];
        let mut total = 0usize;
        loop {
            let n = libc::write(fds[1], chunk.as_ptr().cast(), chunk.len());
            if n <= 0 {
                break;
            }
            total += n as usize;
        }
        libc::close(fds[0]);
        libc::close(fds[1]);
        total
    }
}

/// After a cut-off the stdin writer stops and closes the child's stdin
/// without waiting for the pipe to drain: a grandchild that holds stdin unread
/// and reads it one second after the call returned gets what the pipe had
/// buffered and then EOF. A writer still parked in a blocking write would
/// complete that write once the grandchild started reading, so the grandchild
/// would read more than one pipe's worth.
#[test]
#[cfg(unix)]
fn the_stdin_writer_closes_the_pipe_promptly_after_a_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    let count_file = dir.path().join("count");
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let payload = vec![b'x'; 1024 * 1024];
    // A non-interactive shell points a background list's stdin at /dev/null,
    // so the child's stdin reaches it as fd 3; stdout and stderr go elsewhere
    // so only the writer is left waiting at the cut-off.
    let script = format!(
        "exec 3<&0; (sleep {}; wc -c <&3 > '{}') >/dev/null 2>&1 & exit 0",
        POST_EXIT_DRAIN_WINDOW.as_secs() + 1,
        count_file.display()
    );
    let out = run_checked_with_stdin(&mut sh(&script), &payload, &log, "stdin-holder")
        .expect("a clean child exit");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(drain_cut_off_lines(&cap).len(), 1);
    let count: usize = wait_for_line(&count_file, Duration::from_secs(5))
        .expect("the grandchild must reach EOF on stdin")
        .parse()
        .unwrap();
    let capacity = pipe_capacity();
    assert!(
        count <= capacity,
        "the writer must close stdin at the cut-off, yet the grandchild read \
         {count} bytes from a pipe that holds {capacity}"
    );
}

/// The Windows twin of
/// `a_grandchild_holding_the_pipes_ends_the_drain_after_the_window`: `start /b`
/// leaves a PowerShell wait holding the child's stderr after `cmd` exits, and
/// `run_capture`, which has no timeout and so no Job Object reap, still
/// returns one window after the child exited. The grandchild is ended when
/// the test ends, however it ends.
#[test]
#[cfg(windows)]
fn a_grandchild_holding_the_pipes_ends_the_drain_after_the_window_windows() {
    /// Ends the grandchild named by the pid and creation time it wrote, so
    /// it does not outlive the test holding the handles the test process
    /// inherited from its runner. The process is ended through the handle
    /// its creation time was checked on, so a pid handed to another process
    /// since is never ended.
    struct EndGrandchild(std::path::PathBuf);
    impl Drop for EndGrandchild {
        fn drop(&mut self) {
            unsafe extern "system" {
                fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
                fn GetProcessTimes(
                    process: *mut std::ffi::c_void,
                    creation: *mut u64,
                    exit: *mut u64,
                    kernel: *mut u64,
                    user: *mut u64,
                ) -> i32;
                fn TerminateProcess(process: *mut std::ffi::c_void, code: u32) -> i32;
                fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            }
            const PROCESS_TERMINATE: u32 = 0x0001;
            const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
            // The grandchild writes the file right after it starts, before
            // `run_capture` returns; a test that failed earlier started none,
            // so a short wait is enough.
            let deadline = Instant::now() + Duration::from_secs(5);
            let named = loop {
                let read = std::fs::read_to_string(&self.0).unwrap_or_default();
                let mut words = read.split_whitespace();
                if let (Some(Ok(pid)), Some(Ok(created))) = (
                    words.next().map(str::parse::<u32>),
                    words.next().map(str::parse::<u64>),
                ) {
                    break Some((pid, created));
                }
                if Instant::now() > deadline {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(100));
            };
            let Some((pid, created)) = named else { return };
            // SAFETY: the handle is checked, read, used and closed here.
            unsafe {
                let process = OpenProcess(
                    PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    pid,
                );
                if process.is_null() {
                    return;
                }
                let (mut start, mut exit, mut kernel, mut user) = (0, 0, 0, 0);
                if GetProcessTimes(process, &mut start, &mut exit, &mut kernel, &mut user) != 0
                    && start == created
                {
                    TerminateProcess(process, 1);
                }
                CloseHandle(process);
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("grandchild.pid");
    let _end = EndGrandchild(pid_file.clone());
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let start = Instant::now();
    let out = run_capture(
        &mut cmd_c(&format!(
            "start /b powershell -NoProfile -NonInteractive -Command \
             $PID.ToString() + ' ' + [Diagnostics.Process]::GetCurrentProcess().StartTime.ToFileTimeUtc() \
             ^| Out-File -Encoding ascii '{}'; Start-Sleep -Seconds 30 & echo started",
            pid_file.display()
        )),
        &log,
        "grandchild-holds-pipes",
    )
    .expect("a clean child exit must yield Ok(Output)");
    let elapsed = start.elapsed();
    assert!(
        elapsed >= POST_EXIT_DRAIN_WINDOW
            && elapsed < POST_EXIT_DRAIN_WINDOW + Duration::from_secs(5),
        "the drain must end one window after the child exited, not when the \
         grandchild does ({elapsed:?})"
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "started");
    let cut_off: Vec<String> = cap
        .all_messages()
        .into_iter()
        .filter(|(_, msg)| msg.contains("stopped using the pipes"))
        .map(|(_, msg)| msg)
        .collect();
    assert_eq!(
        cut_off,
        vec![format!(
            "stopped using the pipes of grandchild-holds-pipes {}s after it exited: \
             a process it started still holds them",
            POST_EXIT_DRAIN_WINDOW.as_secs()
        )]
    );
}

/// A reader that hands out `data` and then fails, as a pipe can mid-stream.
struct FailsAfter {
    data: &'static [u8],
}

impl std::io::Read for FailsAfter {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.data.is_empty() {
            return Err(std::io::Error::other("pipe broke"));
        }
        let n = self.data.len().min(buf.len());
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Ok(n)
    }
}

/// A read error mid-line keeps and prints the partial line read before it,
/// alongside the complete lines, and the partial line still goes through the
/// redacter.
#[test]
fn tee_stream_keeps_the_partial_line_read_before_an_error() {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let log = log.with_job_env([("API_TOKEN".to_string(), "longvalue1234".to_string())]);
    let capture = Mutex::new(Vec::new());
    tee_stream(
        FailsAfter {
            data: b"whole\npartial longvalue1234",
        },
        &log,
        false,
        true,
        &capture,
        &AtomicBool::new(false),
    );
    assert_eq!(
        capture.into_inner().unwrap(),
        b"whole\npartial longvalue1234"
    );
    let printed: String = cap
        .all_messages()
        .into_iter()
        .map(|(_, m)| m)
        .collect::<Vec<_>>()
        .join("|");
    assert!(
        printed.contains("partial $API_TOKEN"),
        "tee lost or did not mask the partial line: {printed}"
    );
    assert!(
        !printed.contains("longvalue1234"),
        "the secret in the partial line reached the log: {printed}"
    );
}

/// An unterminated last line the child wrote before exiting is captured even
/// when a grandchild keeps the pipe open past the drain window: the bytes were
/// read before the cut-off, so they are in the output the call returns.
#[test]
#[cfg(unix)]
fn the_unterminated_last_line_read_before_the_cut_off_is_captured() {
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let out = run_capture(
        &mut sh("printf 'tail-no-nl'; sleep 30 &"),
        &log,
        "grandchild-holds-pipes",
    )
    .expect("a clean child exit must yield Ok(Output)");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "tail-no-nl");
    assert_eq!(
        drain_cut_off_lines(&cap).len(),
        1,
        "the call must end at the cut-off, with the grandchild still holding the pipe"
    );
    let printed: String = cap
        .all_messages()
        .into_iter()
        .map(|(_, m)| m)
        .collect::<Vec<_>>()
        .join("|");
    assert!(
        !printed.contains("tail-no-nl"),
        "an unterminated line still held back at the cut-off must not be printed: {printed}"
    );
}

/// Hands out at most 1 KiB per read, the way a pipe often delivers a chatty
/// child's output, so a reader that rescans what it holds per read does so
/// thousands of times.
struct Trickle<'a> {
    data: &'a [u8],
}

impl std::io::Read for Trickle<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.data.len().min(buf.len()).min(1024);
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Ok(n)
    }
}

/// Yields one unterminated chunk, then raises the abandon flag on the next read
/// and reports end of stream, as a drain cut-off arriving mid-line would.
struct AbandonsAfterOneChunk<'a> {
    sent: bool,
    abandon: &'a std::sync::atomic::AtomicBool,
}

impl std::io::Read for AbandonsAfterOneChunk<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.sent {
            self.abandon
                .store(true, std::sync::atomic::Ordering::Release);
            return Ok(0);
        }
        self.sent = true;
        let data = b"tail-no-nl";
        buf[..data.len()].copy_from_slice(data);
        Ok(data.len())
    }
}

/// An unterminated line read before the drain cut-off is kept in the capture,
/// but the held-back text is not printed once the stream is abandoned.
#[test]
fn an_unterminated_line_held_back_at_the_cut_off_is_captured_but_not_printed() {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let capture = Mutex::new(Vec::new());
    let abandon = AtomicBool::new(false);
    tee_stream(
        AbandonsAfterOneChunk {
            sent: false,
            abandon: &abandon,
        },
        &log,
        false,
        true,
        &capture,
        &abandon,
    );
    assert_eq!(capture.into_inner().unwrap(), b"tail-no-nl");
    let printed: Vec<String> = cap.all_messages().into_iter().map(|(_, m)| m).collect();
    assert!(
        printed.iter().all(|m| !m.contains("tail-no-nl")),
        "the held-back line was printed after the cut-off: {printed:?}"
    );
}

/// A multi-megabyte line with no terminator (single-line JSON at `-v`) is
/// captured byte for byte and printed once, in time linear in its length.
/// The bound is loose so a slow machine passes; rescanning everything held
/// back on every read took far longer than that on this input (about 11 s in a debug build).
#[test]
fn tee_stream_handles_a_long_unterminated_line_in_linear_time() {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    let line: String = (0..4 * 1024 * 1024)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect();
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let capture = Mutex::new(Vec::new());
    let started = Instant::now();
    tee_stream(
        Trickle {
            data: line.as_bytes(),
        },
        &log,
        false,
        true,
        &capture,
        &AtomicBool::new(false),
    );
    let elapsed = started.elapsed();
    assert_eq!(capture.into_inner().unwrap(), line.as_bytes());
    let printed = cap
        .all_messages()
        .into_iter()
        .filter(|(_, m)| m.contains(&line))
        .count();
    assert_eq!(printed, 1, "the line must be printed exactly once");
    assert!(
        elapsed < Duration::from_secs(5),
        "teeing one 4 MiB line took {elapsed:?}"
    );
}

/// Every production `process::exit` goes through [`exit_ending_children`],
/// which ends the child trees and puts back the console code pages a
/// batch-file hook switched, since `std::process::exit` runs no destructor.
/// A function that calls `process::exit` itself must be in `DIRECT_EXITS`
/// with the reason it needs no such step, and an entry that matches no
/// function fails. `use std::process::exit` is refused, so a bare `exit(`
/// cannot hide a call.
#[test]
fn every_process_exit_ends_the_child_trees_first() {
    use crate::test_helpers::test_sources::{cached_regex, production_corpus};
    const DIRECT_EXITS: &[(&str, &str, &str)] = &[
        (
            "core/src/run/process_tree.rs",
            "exit_ending_children",
            "the helper itself, which ends the child trees and puts back the console first",
        ),
        (
            "core/src/run/process_tree.rs",
            "watcher",
            "runs after end_children_and_restore_console and is never reached past the re-raised signal",
        ),
        (
            "xtask/src/main.rs",
            "main",
            "the repository's build helper, which starts no hook or tracked child tree",
        ),
    ];
    let call = cached_regex(r"\bprocess\s*::\s*exit\s*\(".to_string());
    let name = cached_regex(r"\bfn\s+(\w+)".to_string());
    let mut offenders = Vec::new();
    let mut hits = vec![0usize; DIRECT_EXITS.len()];
    for source in production_corpus() {
        let path = source.path.display().to_string().replace('\\', "/");
        if imports_process_exit(&source.text) {
            offenders.push(format!("{path}: use std::process::exit"));
        }
        for body in &source.bodies {
            let code: String = body
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            if !call.is_match(&code) {
                continue;
            }
            let function = name
                .captures(body)
                .map_or("?", |c| c.get(1).map_or("?", |m| m.as_str()));
            match DIRECT_EXITS
                .iter()
                .position(|(file, f, _)| path.ends_with(file) && *f == function)
            {
                Some(at) => hits[at] += 1,
                None => offenders.push(format!("{path}: fn {function}")),
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "exit through anodizer_core::run::exit_ending_children: {offenders:#?}"
    );
    for ((file, function, _), hits) in DIRECT_EXITS.iter().zip(&hits) {
        assert!(
            *hits > 0,
            "{file}: fn {function} has no process::exit; remove the entry"
        );
    }
}

/// Whether `text` imports `std::process::exit`, or the `process` module
/// under another name, in any `use` item: `use std::process::exit;`,
/// `use std::{process::exit};`, `use std::{io, process::{exit}};`,
/// `use std::process::{self, exit};`, `use std::process as p;`. Comment
/// lines are skipped.
fn imports_process_exit(text: &str) -> bool {
    use crate::test_helpers::test_sources::cached_regex;
    let code: String = text
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let item = cached_regex(r"\buse\b[^;]*;");
    let exit = cached_regex(
        r"\bprocess\s*::\s*(?:exit\b|\{[^}]*\bexit\b)|\bprocess\s+as\s+\w|\bprocess\s*::\s*\{[^}]*\bself\s+as\b",
    );
    item.find_iter(&code)
        .any(|found| exit.is_match(found.as_str()))
}

#[test]
fn an_exit_import_is_found_in_every_spelling() {
    for import in [
        "use std::process::exit;",
        "use ::std::process::exit as quit;",
        "use std::{process::exit};",
        "use std::{io, process::exit};",
        "use std::{process::{exit}};",
        "use std::{io::Write, process::{Command, exit}};",
        "use std::process::{self, exit};",
        "use std::process::{\n    Command,\n    exit,\n};",
        "use std::process as p;",
        "use std::process::{self as p, Command};",
    ] {
        assert!(imports_process_exit(import), "not found: {import}");
    }
    for import in [
        "use std::process;",
        "use std::process::{Command, ExitStatus};",
        "use std::{io, process::Command};",
        "use std::{process::{self, Command}, thread};",
        "use crate::run::exit_ending_children;",
        "use std::io::exit_code;",
        "// use std::process::exit;",
    ] {
        assert!(!imports_process_exit(import), "reported: {import}");
    }
}

/// The recorders: the only production functions that may call a disallowed
/// `Command` method, each under `#[expect(clippy::disallowed_methods)]`.
const RECORDERS: &[(&str, &str)] = &[
    ("core/src/run/untimed.rs", "spawn_recorded"),
    ("core/src/run/untimed.rs", "ending_tool_output_reading"),
    ("core/src/run/untimed.rs", "start"),
    ("core/src/run/exec.rs", "capture_inner"),
];

/// The two sources outside the shipped binary that may carry an inner
/// `#![allow(clippy::disallowed_methods)]`.
const OUTSIDE_THE_BINARY: &[&str] = &["core/src/test_helpers/mod.rs", "xtask/src/main.rs"];

/// The attribute whose `#` is at `start` in a source whose literals are
/// empty ([`without_comments_or_literals`]), up to its closing `]`, and the
/// offset just past it. `None` when no `[` follows the `#`.
///
/// [`without_comments_or_literals`]: crate::test_helpers::test_sources::without_comments_or_literals
fn attribute_at(code: &str, start: usize) -> Option<(&str, usize)> {
    let mut depth = 0usize;
    for (offset, c) in code[start..].char_indices() {
        match c {
            '[' => depth += 1,
            ']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    let end = start + offset + 1;
                    return Some((&code[start..end], end));
                }
            }
            '#' | '!' => {}
            _ if depth == 0 && !c.is_whitespace() => return None,
            _ => {}
        }
    }
    None
}

/// The text of the item that follows an attribute ending at `at`: past any
/// further attributes and whitespace. Comments are already gone.
fn item_after(code: &str, mut at: usize) -> &str {
    loop {
        let rest = code[at..].trim_start();
        at = code.len() - rest.len();
        match rest
            .starts_with('#')
            .then(|| attribute_at(code, at))
            .flatten()
        {
            Some((_, end)) => at = end,
            None => return rest,
        }
    }
}

/// What one production source (comments left out and literals emptied) says about spawn
/// exemptions: the functions carrying `#[expect(clippy::disallowed_methods)]`
/// and every offender, each with its own advice. `path` is the source's
/// path with `/` separators.
fn spawn_exemptions(path: &str, code: &str) -> (Vec<String>, Vec<String>) {
    use crate::test_helpers::test_sources::cached_regex;
    let attribute_start = cached_regex(r"#\s*!?\s*\[");
    let lint = cached_regex(r"\bclippy\s*::\s*disallowed_methods\b");
    let group = cached_regex(r"\bclippy\s*::\s*(?:style|all)\b|\bwarnings\b");
    let silences = cached_regex(r"\b(?:allow|expect)\s*\(");
    let inner = cached_regex(r"^#\s*!");
    let test_only = cached_regex(r"^#\s*!?\s*\[\s*cfg_attr\s*\(\s*test\s*,");
    let inner_test_allow = cached_regex(r"^#\s*!\s*\[\s*cfg_attr\s*\(\s*test\s*,\s*allow\s*\(");
    let inner_allow = cached_regex(r"^#\s*!\s*\[\s*allow\s*\(");
    let outer_expect = cached_regex(r"^#\s*\[\s*expect\s*\(");
    let fn_item = cached_regex(
        r#"^(?:pub(?:\s*\([^)]*\))?\s+)?(?:(?:const|async|unsafe|safe|default)\s+|extern\s+(?:"[^"]*"\s+)?)*fn\s+(\w+)"#,
    );
    let outside = OUTSIDE_THE_BINARY.iter().any(|f| path.ends_with(f));
    let mut found: Vec<String> = Vec::new();
    let mut offenders = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut at = 0;
    while let Some(m) = attribute_start.find_at(code, at) {
        let Some((attr, end)) = attribute_at(code, m.start()) else {
            at = m.end();
            continue;
        };
        spans.push((m.start(), end));
        at = end;
        let shown = attr.split_whitespace().collect::<Vec<_>>().join(" ");
        if silences.is_match(attr) && group.is_match(attr) && !test_only.is_match(attr) {
            offenders.push(format!(
                "{path}: `{shown}` silences clippy::disallowed_methods through its group \
                 (clippy::style, clippy::all or warnings); allow each lint it means by name"
            ));
        }
        if !lint.is_match(attr) {
            continue;
        }
        if inner.is_match(attr) {
            if inner_test_allow.is_match(attr) || (outside && inner_allow.is_match(attr)) {
                continue;
            }
            if inner_allow.is_match(attr) {
                offenders.push(format!(
                    "{path}: `{shown}` allows spawns outside test code; only {OUTSIDE_THE_BINARY:?} may"
                ));
                continue;
            }
        } else if outer_expect.is_match(attr) {
            let item = item_after(code, end);
            match fn_item.captures(item) {
                Some(c) => found.push(c[1].to_string()),
                None => {
                    let head = item.lines().next().unwrap_or("").trim();
                    offenders.push(format!(
                        "{path}: `{shown}` sits on `{head}`, not on a fn; put it on a recorder \
                         function listed in RECORDERS"
                    ));
                }
            }
            continue;
        }
        offenders.push(format!(
            "{path}: `{shown}` names clippy::disallowed_methods; only a recorder's \
             #[expect(…)] and a crate root's #![cfg_attr(test, allow(…))] may"
        ));
    }
    for m in lint.find_iter(code) {
        if !spans.iter().any(|&(s, e)| s <= m.start() && m.end() <= e) {
            offenders.push(format!(
                "{path}: clippy::disallowed_methods is named outside an attribute"
            ));
        }
    }
    for (i, function) in found.iter().enumerate() {
        if found[..i].contains(function) {
            offenders.push(format!(
                "{path}: fn {function} carries #[expect(clippy::disallowed_methods)] more than once; \
                 give each recorder its own name"
            ));
        } else if !RECORDERS
            .iter()
            .any(|(file, f)| path.ends_with(file) && f == function)
        {
            offenders.push(format!(
                "{path}: fn {function} spawns outside the recorded helpers; run it through \
                 anodizer_core::run::RecordedCommand or a run_* helper"
            ));
        }
    }
    (found, offenders)
}

/// Whether `path` (`/` separators) is a crate root or an integration test
/// root: `src/lib.rs`, `src/main.rs`, `tests/<name>.rs` or
/// `tests/<dir>/main.rs` of a crate.
fn is_target_root(path: &str) -> bool {
    crate::test_helpers::test_sources::cached_regex(
        r"/crates/[^/]+/(?:src/(?:lib|main)\.rs|tests/[^/]+\.rs|tests/[^/]+/main\.rs)$",
    )
    .is_match(path)
}

/// Whether a crate or test root (comments removed) lets its test code spawn:
/// `#![cfg_attr(test, allow(clippy::disallowed_methods, …))]`, or a plain
/// inner allow in a root outside the shipped binary.
fn root_allows_test_spawns(path: &str, code: &str) -> bool {
    use crate::test_helpers::test_sources::cached_regex;
    let test_allow = cached_regex(
        r"#\s*!\s*\[\s*cfg_attr\s*\(\s*test\s*,\s*allow\s*\(\s*clippy\s*::\s*disallowed_methods\b",
    );
    let inner_allow = cached_regex(r"#\s*!\s*\[\s*allow\s*\(\s*clippy\s*::\s*disallowed_methods\b");
    test_allow.is_match(code)
        || (OUTSIDE_THE_BINARY.iter().any(|f| path.ends_with(f)) && inner_allow.is_match(code))
}

/// The paths `clippy.toml` must disallow: every way to start a process
/// outside the recorders.
const DISALLOWED_SPAWNS: [&str; 6] = [
    "std::process::Command::output",
    "std::process::Command::spawn",
    "std::process::Command::status",
    "tokio::process::Command::output",
    "tokio::process::Command::spawn",
    "tokio::process::Command::status",
];

/// What a `clippy.toml` gets wrong about the spawn lint: its
/// `disallowed-methods` array must hold an entry for each of
/// [`DISALLOWED_SPAWNS`], each with a non-empty `reason`, and no entry may
/// carry `allow-invalid`. Clippy only warns of a path that names no
/// function, and `-D warnings` does not make that warning an error, so a
/// misspelled or `allow-invalid` entry would turn itself off in silence. An
/// entry for any other path disallows something more and is left alone.
fn clippy_config_offenders(text: &str) -> Vec<String> {
    let config: toml::Table = match text.parse() {
        Ok(config) => config,
        Err(e) => return vec![format!("clippy.toml does not parse: {e}")],
    };
    let entries = config
        .get("disallowed-methods")
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut offenders = Vec::new();
    let mut paths = Vec::new();
    for entry in entries {
        // Clippy takes a plain path string as an entry with no reason.
        if let Some(path) = entry.as_str() {
            paths.push(path);
            offenders.push(format!(
                "clippy.toml: disallowed-methods entry `{path}` has no reason; write {{ path = \"{path}\", reason = \"…\" }} naming the recorded helper to use"
            ));
            continue;
        }
        let Some(entry) = entry.as_table() else {
            offenders.push(format!(
                "clippy.toml: disallowed-methods entry `{entry}` is neither a path nor a table; write {{ path = \"…\", reason = \"…\" }}"
            ));
            continue;
        };
        let path = entry
            .get("path")
            .and_then(toml::Value::as_str)
            .unwrap_or("");
        paths.push(path);
        if entry
            .get("reason")
            .and_then(toml::Value::as_str)
            .is_none_or(|r| r.trim().is_empty())
        {
            offenders.push(format!(
                "clippy.toml: disallowed-methods entry `{path}` has no reason; name the recorded helper to use"
            ));
        }
        if entry.contains_key("allow-invalid") {
            offenders.push(format!(
                "clippy.toml: disallowed-methods entry `{path}` carries allow-invalid, which hides a path that names no function"
            ));
        }
    }
    for wanted in DISALLOWED_SPAWNS {
        if !paths.contains(&wanted) {
            offenders.push(format!(
                "clippy.toml: disallowed-methods has no entry for `{wanted}`"
            ));
        }
    }
    offenders
}

/// Whether a lint name silences clippy::disallowed_methods: the lint itself
/// or a group that holds it. Cargo and rustc read `-` in a lint name as `_`,
/// so `clippy::disallowed-methods` names the lint too.
fn names_the_spawn_lint(lint: &str) -> bool {
    matches!(
        lint.trim().replace('-', "_").as_str(),
        "clippy::disallowed_methods" | "clippy::style" | "clippy::all" | "warnings"
    )
}

/// A Cargo manifest's lint tables (`[lints.*]` and `[workspace.lints.*]`)
/// that set the spawn lint or a group holding it to `allow`, which silences
/// it with no attribute in the source.
fn lint_table_offenders(path: &str, text: &str) -> Vec<String> {
    let manifest: toml::Table = match text.parse() {
        Ok(manifest) => manifest,
        Err(e) => return vec![format!("{path} does not parse: {e}")],
    };
    let tables = [
        ("lints", manifest.get("lints")),
        (
            "workspace.lints",
            manifest.get("workspace").and_then(|w| w.get("lints")),
        ),
    ];
    let mut offenders = Vec::new();
    for (key, lints) in tables {
        let Some(lints) = lints.and_then(toml::Value::as_table) else {
            continue;
        };
        for (tool, table) in lints {
            let Some(table) = table.as_table() else {
                continue;
            };
            for (lint, level) in table {
                let name = if tool == "rust" {
                    lint.clone()
                } else {
                    format!("{tool}::{lint}")
                };
                let level = level
                    .as_str()
                    .or_else(|| level.get("level").and_then(toml::Value::as_str))
                    .unwrap_or("");
                if names_the_spawn_lint(&name) && level == "allow" {
                    offenders.push(format!(
                        "{path}: [{key}.{tool}] {lint} = \"allow\" silences clippy::disallowed_methods; \
                         allow each lint it means by name"
                    ));
                }
            }
        }
    }
    offenders
}

/// A cargo config's `[build]` and `[target.*]` rustflags that allow the
/// spawn lint or a group holding it (`-A`, `--allow`), cap every lint
/// (`--cap-lints`), keep a lint a warning under `-D warnings`
/// (`--force-warn`), add a crate-level allow (`-Z crate-attr=…`) or read
/// more arguments from a file (`@path`), an `[env]` `CLIPPY_CONF_DIR`,
/// `CLIPPY_ARGS` or `RUSTC_BOOTSTRAP` in any case, a `[build]` rustc wrapper,
/// and an `[alias]` named clippy in any case or one that runs clippy, each of
/// which silences it with no attribute in the source. Clippy's own arguments
/// come after rustflags and rustc takes the last level given, so a rustflags
/// `-W warnings` or `-W <lint>` is overridden by `-D warnings` and is left
/// alone. A `host` config (one outside the repository) may name sccache as
/// its wrapper, which caches the compile and adds no flag.
fn rustflags_offenders(path: &str, text: &str, host: bool) -> Vec<String> {
    let config: toml::Table = match text.parse() {
        Ok(config) => config,
        Err(e) => return vec![format!("{path} does not parse: {e}")],
    };
    let mut sections: Vec<(String, &toml::Value)> = Vec::new();
    if let Some(flags) = config.get("build").and_then(|b| b.get("rustflags")) {
        sections.push(("build".to_string(), flags));
    }
    if let Some(targets) = config.get("target").and_then(toml::Value::as_table) {
        for (target, table) in targets {
            if let Some(flags) = table.get("rustflags") {
                sections.push((format!("target.{target}"), flags));
            }
        }
    }
    let words_of = |value: &toml::Value| -> Vec<String> {
        match value {
            toml::Value::String(s) => s.split_whitespace().map(str::to_string).collect(),
            toml::Value::Array(items) => items
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        }
    };
    let mut offenders = Vec::new();
    // [env] reaches clippy-driver, which cargo starts as a rustc invocation,
    // so it can point clippy at another config, replace its arguments or let
    // a stable rustc take `-Z crate-attr=allow(…)`. A Windows process reads
    // its environment in any case.
    if let Some(env) = config.get("env").and_then(toml::Value::as_table) {
        for key in env.keys() {
            if ["CLIPPY_CONF_DIR", "CLIPPY_ARGS", "RUSTC_BOOTSTRAP"]
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name))
            {
                offenders.push(format!(
                    "{path}: [env] {key} reaches clippy-driver, where another config, argument list or unstable option silences clippy::disallowed_methods; remove it"
                ));
            }
        }
    }
    // Cargo runs `<wrapper> clippy-driver rustc …`, so a wrapper can append
    // any flag to the clippy run.
    if let Some(build) = config.get("build").and_then(toml::Value::as_table) {
        for key in ["rustc-wrapper", "rustc-workspace-wrapper"] {
            let Some(wrapper) = build.get(key) else {
                continue;
            };
            let program = wrapper.as_str().unwrap_or_default();
            // Split on both separators: a Windows runner's path is read on
            // every host.
            let name = program.rsplit(['/', '\\']).next().unwrap_or_default();
            let sccache =
                name.eq_ignore_ascii_case("sccache") || name.eq_ignore_ascii_case("sccache.exe");
            if host && (program.is_empty() || sccache) {
                continue;
            }
            offenders.push(format!(
                "{path}: [build] {key} = {wrapper} runs clippy-driver through a wrapper that can append a flag which silences clippy::disallowed_methods; remove it"
            ));
        }
    }
    // Cargo runs an alias named clippy in place of cargo-clippy, with only a
    // warning that it shadows the external subcommand.
    if let Some(aliases) = config.get("alias").and_then(toml::Value::as_table) {
        for (alias, expansion) in aliases {
            if alias.eq_ignore_ascii_case("clippy") {
                offenders.push(format!(
                    "{path}: [alias] {alias} replaces cargo clippy itself, so `cargo clippy` runs whatever the alias names; remove it"
                ));
            } else if words_of(expansion)
                .iter()
                .any(|word| word.eq_ignore_ascii_case("clippy"))
            {
                offenders.push(format!(
                    "{path}: [alias] {alias} runs clippy under another name, whose flags the workflow lint-flags check does not read; run cargo clippy by name"
                ));
            }
        }
    }
    for (section, flags) in sections {
        let words = words_of(flags);
        for (i, word) in words.iter().enumerate() {
            let word = word.as_str();
            let next = words.get(i + 1).map_or("", String::as_str);
            let allowed = match word {
                "-A" | "--allow" => Some(next),
                w => w
                    .strip_prefix("--allow=")
                    .or_else(|| w.strip_prefix("-A").filter(|l| !l.is_empty())),
            };
            // rustc reads `@path` as more arguments from that file, which
            // this scan does not open.
            if word.starts_with('@') {
                offenders.push(format!(
                    "{path}: [{section}] rustflags `{word}` reads more rustc arguments from a file this scan does not open, so whether it silences clippy::disallowed_methods is unknown; write the flags in the config"
                ));
                continue;
            }
            let caps = word == "--cap-lints" || word.starts_with("--cap-lints=");
            let forces = word == "--force-warn" || word.starts_with("--force-warn=");
            let crate_attr = match word {
                "-Z" => next.starts_with("crate-attr"),
                w => w.starts_with("-Zcrate-attr"),
            };
            if caps || forces || crate_attr || allowed.is_some_and(names_the_spawn_lint) {
                offenders.push(format!(
                    "{path}: [{section}] rustflags `{word}{}` silences clippy::disallowed_methods; \
                     allow each lint it means by name in the source",
                    if matches!(
                        word,
                        "-A" | "--allow" | "--cap-lints" | "--force-warn" | "-Z"
                    ) {
                        format!(" {next}")
                    } else {
                        String::new()
                    }
                ));
            }
        }
    }
    offenders
}

/// Every cargo config cargo reads for a crate inside the workspace: the
/// `.cargo/config.toml` and the legacy `.cargo/config` of the crate's
/// directory and of each directory above it up to the filesystem root, then
/// those of `cargo_home`. A legacy file is an offender of its own, since
/// cargo reads it in place of a `config.toml` beside it with only a
/// deprecation warning, and both are read through [`rustflags_offenders`].
/// A config outside the workspace root is the host's (a runner's or a
/// developer's) and is shown by its full path. Returns the configs found and
/// the offenders.
fn cargo_config_offenders(
    root: &std::path::Path,
    crate_dirs: &[std::path::PathBuf],
    cargo_home: Option<&std::path::Path>,
) -> (std::collections::BTreeSet<std::path::PathBuf>, Vec<String>) {
    let root = root
        .canonicalize()
        .expect("canonicalize the workspace root");
    let mut configs = std::collections::BTreeSet::new();
    let mut add = |dir: &std::path::Path| {
        for name in ["config", "config.toml"] {
            let file = dir.join(name);
            if file.is_file() {
                configs.insert(file);
            }
        }
    };
    for dir in crate_dirs {
        let dir = dir.canonicalize().expect("canonicalize a crate directory");
        for at in dir.ancestors() {
            add(&at.join(".cargo"));
        }
    }
    if let Some(home) = cargo_home.and_then(|home| home.canonicalize().ok()) {
        add(&home);
    }
    let mut offenders = Vec::new();
    for file in &configs {
        let shown = file
            .strip_prefix(&root)
            .unwrap_or(file)
            .display()
            .to_string()
            .replace('\\', "/");
        if file.file_name().is_some_and(|name| name == "config") {
            offenders.push(format!(
                "{shown}: cargo reads this legacy config in place of a .cargo/config.toml beside it, with only a deprecation warning; move its settings into .cargo/config.toml and remove it"
            ));
        }
        let text = std::fs::read_to_string(file).unwrap_or_else(|e| panic!("read {shown}: {e}"));
        offenders.extend(rustflags_offenders(&shown, &text, !file.starts_with(&root)));
    }
    (configs, offenders)
}

/// Clippy reads its config from the first `.clippy.toml` or `clippy.toml`
/// it finds from a crate's directory upward, `.clippy.toml` first, so any
/// such file in a crate directory, between it and the workspace root, or a
/// `.clippy.toml` at the root replaces the root `clippy.toml` and drops its
/// disallowed-methods for the crates below it.
fn clippy_config_shadows(root: &std::path::Path, crate_dirs: &[std::path::PathBuf]) -> Vec<String> {
    let root = root
        .canonicalize()
        .expect("canonicalize the workspace root");
    let kept = root.join("clippy.toml");
    let mut shadows = std::collections::BTreeSet::new();
    for dir in crate_dirs {
        let dir = dir.canonicalize().expect("canonicalize a crate directory");
        for at in dir.ancestors().take_while(|at| at.starts_with(&root)) {
            for name in [".clippy.toml", "clippy.toml"] {
                let file = at.join(name);
                if file != kept && file.is_file() {
                    shadows.insert(file);
                }
            }
        }
    }
    shadows
        .into_iter()
        .map(|file| {
            let shown = file.strip_prefix(&root).unwrap_or(&file);
            format!(
                "{}: clippy reads this config in place of the root clippy.toml for the crates below it, which drops the spawn rule; remove it",
                shown.display().to_string().replace('\\', "/")
            )
        })
        .collect()
}

/// Every production spawn goes through `RecordedCommand`, `ShellCommand`'s
/// recorded runners or a `run_*` helper, so an exit of anodizer ends every
/// child it started. `clippy.toml` disallows `Command::spawn`, `status` and
/// `output` (std and tokio), and clippy resolves the receiver's type, so an
/// HTTP response's `.status()` is never reported. The recorders are the only
/// production functions that may call them, each under
/// `#[expect(clippy::disallowed_methods)]`, so an expect that no longer
/// matches a call fails clippy too. An allow or expect of a group that holds
/// the lint (`clippy::style`, `clippy::all`, `warnings`) would silence it, so
/// none is allowed in production code, nor in a Cargo lint table or a cargo
/// config's rustflags or `[env]`, and no other clippy config may replace the
/// root one for any crate. `clippy.toml` is parsed, so an entry in a comment or
/// under another key does not count. Test code is allowed through one
/// `cfg_attr(test, allow(…))` in every crate root and integration test root;
/// `test_helpers/` and `xtask` carry a plain `allow` of their own.
#[test]
fn every_spawn_exemption_is_a_listed_recorder() {
    use crate::test_helpers::test_sources::{
        production_corpus, without_comments, without_comments_or_literals, workspace_sources,
    };
    let mut found: Vec<(String, String)> = Vec::new();
    let mut offenders = Vec::new();
    for source in production_corpus() {
        let path = source.path.display().to_string().replace('\\', "/");
        let (functions, mut own) =
            spawn_exemptions(&path, &without_comments_or_literals(&source.text));
        found.extend(functions.into_iter().map(|f| (path.clone(), f)));
        offenders.append(&mut own);
    }
    for (file, function) in RECORDERS {
        if !found
            .iter()
            .any(|(path, f)| path.ends_with(file) && f == function)
        {
            offenders.push(format!(
                "{file}: fn {function} carries no #[expect(clippy::disallowed_methods)]; remove its RECORDERS entry"
            ));
        }
    }
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |rel: &str| {
        std::fs::read_to_string(workspace.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    };
    offenders.extend(clippy_config_offenders(&read("clippy.toml")));
    offenders.extend(clippy_config_shadows(
        &workspace,
        &crate::test_helpers::test_sources::workspace_crate_dirs(),
    ));
    offenders.extend(lint_table_offenders("Cargo.toml", &read("Cargo.toml")));
    let mut manifests = 0usize;
    for dir in crate::test_helpers::test_sources::workspace_crate_dirs() {
        let manifest = dir.join("Cargo.toml");
        if let Ok(text) = std::fs::read_to_string(&manifest) {
            manifests += 1;
            let shown = manifest.display().to_string().replace('\\', "/");
            offenders.extend(lint_table_offenders(&shown, &text));
        }
    }
    assert!(manifests > 30, "the scan read {manifests} crate manifests");
    // Cargo reads $CARGO_HOME's config after every directory's, so a CI
    // runner's is held too. A developer's own config is theirs: a host
    // wrapper or flag there fails the spawn gate canary of `task clippy`.
    let cargo_home = if crate::env_source::runs_under_ci() {
        std::env::var_os("CARGO_HOME")
            .filter(|home| !home.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                    .map(|home| std::path::PathBuf::from(home).join(".cargo"))
            })
    } else {
        eprintln!(
            "every_spawn_exemption_is_a_listed_recorder: CI is not set, so the cargo home config of this host is not read"
        );
        None
    };
    let (configs, found) = cargo_config_offenders(
        &workspace,
        &crate::test_helpers::test_sources::workspace_crate_dirs(),
        cargo_home.as_deref(),
    );
    assert!(!configs.is_empty(), "the scan read no cargo config");
    offenders.extend(found);
    let mut roots = 0usize;
    for path in workspace_sources() {
        let shown = path.display().to_string().replace('\\', "/");
        if !is_target_root(&shown) {
            continue;
        }
        roots += 1;
        let text = std::fs::read_to_string(&path).expect("read a crate root");
        if !root_allows_test_spawns(&shown, &without_comments(&text)) {
            offenders.push(format!(
                "{shown}: no #![cfg_attr(test, allow(clippy::disallowed_methods, reason = \"…\"))], \
                 so this target's test code cannot spawn; add it"
            ));
        }
    }
    assert!(roots > 60, "the scan read {roots} crate and test roots");
    assert!(
        offenders.is_empty(),
        "spawn exemption offenders: {offenders:#?}"
    );
}

/// The scans above read every channel they know; the spawn gate canary
/// proves the gate in the environment clippy really runs in. Its crate
/// disallows the same methods as the root `clippy.toml`, `task clippy` (and
/// so `task lint`) ends with `task clippy:canary`, and ci.yml runs a "Spawn
/// gate canary" step after each clippy run of the clippy job and the macOS
/// test leg, under the same `if:` as that run.
#[test]
fn the_spawn_gate_canary_runs_wherever_clippy_holds_the_gate() {
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |rel: &str| {
        std::fs::read_to_string(workspace.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    };
    let methods = |rel: &str| -> toml::Value {
        let config: toml::Table = read(rel).parse().unwrap_or_else(|e| panic!("{rel}: {e}"));
        config
            .get("disallowed-methods")
            .cloned()
            .unwrap_or_else(|| panic!("{rel} has no disallowed-methods"))
    };
    assert_eq!(
        methods("tests/spawn-gate-canary/clippy.toml"),
        methods("clippy.toml"),
        "the canary's clippy.toml must disallow what the root one does"
    );
    let canary = read("tests/spawn-gate-canary/src/lib.rs");
    assert!(
        canary.contains("std::process::Command::new(\"true\").spawn()"),
        "the canary must call Command::spawn directly"
    );

    let tasks: serde_yaml_ng::Value = serde_yaml_ng::from_str(&read("Taskfile.yml")).unwrap();
    let cmds = |task: &str| -> Vec<String> {
        tasks["tasks"][task]["cmds"]
            .as_sequence()
            .unwrap_or_else(|| panic!("Taskfile task {task} has no cmds"))
            .iter()
            .map(|cmd| match cmd {
                serde_yaml_ng::Value::String(s) => s.clone(),
                other => other["task"]
                    .as_str()
                    .map(|t| format!("task: {t}"))
                    .unwrap_or_default(),
            })
            .collect()
    };
    let clippy = cmds("clippy");
    assert_eq!(
        clippy.last().map(String::as_str),
        Some("task: clippy:canary"),
        "task clippy must end with the canary: {clippy:?}"
    );
    assert!(
        cmds("lint").iter().any(|c| c == "task: clippy"),
        "task lint must run task clippy"
    );
    let guard = cmds("clippy:canary").join("\n");
    for needle in [
        "rm -rf target/spawn-gate-canary",
        "--manifest-path tests/spawn-gate-canary/Cargo.toml",
        "\"$rc\" != 101",
        "disallowed method",
        "the spawn gate is lowered in this environment",
    ] {
        assert!(
            guard.contains(needle),
            "task clippy:canary lost `{needle}`:\n{guard}"
        );
    }

    let ci: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&read(".github/workflows/ci.yml")).unwrap();
    for (job, clippy_step) in [("clippy", "Clippy"), ("test", "Clippy (macOS)")] {
        let steps = ci["jobs"][job]["steps"]
            .as_sequence()
            .unwrap_or_else(|| panic!("ci.yml job {job} has no steps"));
        let at = |name: &str| {
            steps
                .iter()
                .position(|step| step["name"].as_str() == Some(name))
        };
        let run =
            at(clippy_step).unwrap_or_else(|| panic!("ci.yml {job} has no step {clippy_step}"));
        let canary = at("Spawn gate canary")
            .unwrap_or_else(|| panic!("ci.yml {job} has no Spawn gate canary step"));
        assert!(
            canary > run,
            "ci.yml {job}: the canary must run after {clippy_step}"
        );
        assert_eq!(
            steps[canary]["run"].as_str().map(str::trim),
            Some("task clippy:canary"),
            "ci.yml {job}: the canary step runs task clippy:canary"
        );
        assert_eq!(
            steps[canary]["if"], steps[run]["if"],
            "ci.yml {job}: the canary runs under the same if: as {clippy_step}"
        );
    }
}

/// Each spelling the exemption scan reads, in both directions.
#[test]
fn a_spawn_exemption_is_credited_to_the_item_it_sits_on() {
    use crate::test_helpers::test_sources::without_comments_or_literals;
    let untimed = "crates/core/src/run/untimed.rs";
    let read = |path: &str, code: &str| spawn_exemptions(path, &without_comments_or_literals(code));

    let listed = "/// Spawns.\n#[expect(\n    clippy::disallowed_methods,\n    reason = \"the recorder\"\n)]\n#[cfg(unix)]\npub(super) unsafe fn spawn_recorded() {}\n";
    assert_eq!(
        read(untimed, listed),
        (vec!["spawn_recorded".to_string()], vec![])
    );

    let on_a_statement = "pub(super) fn zz_probe_d() -> bool {\n    #[expect(clippy::disallowed_methods, reason = \"probe\")]\n    let ok = Command::new(\"x\").status().is_ok();\n    ok\n}\n#[expect(clippy::disallowed_methods, reason = \"the recorder\")]\npub(super) fn spawn_recorded() {}\n";
    let (found, offenders) = read(untimed, on_a_statement);
    assert_eq!(found, ["spawn_recorded"]);
    assert_eq!(offenders.len(), 1, "{offenders:#?}");
    assert!(
        offenders[0].contains("sits on `let ok = Command::new(\"\").status().is_ok();`"),
        "{offenders:#?}"
    );

    let on_an_impl = "#[expect(clippy::disallowed_methods)]\nimpl Spawner for X {\n    fn spawn_recorded() {}\n}\n";
    let (found, offenders) = read(untimed, on_an_impl);
    assert!(found.is_empty(), "{found:?}");
    assert!(
        offenders.len() == 1 && offenders[0].contains("sits on `impl Spawner for X {`"),
        "{offenders:#?}"
    );

    let after_an_open_bracket_in_a_literal =
        "const OPEN: &str = \"#[\";\n#[expect(clippy::disallowed_methods)]\nconst X: u8 = 1;\n";
    let (_, offenders) = read(untimed, after_an_open_bracket_in_a_literal);
    assert!(
        offenders.len() == 1 && offenders[0].contains("sits on `const X: u8 = 1;`"),
        "{offenders:#?}"
    );

    let in_a_comment = "// #[expect(clippy::disallowed_methods)]\n/* #[expect(clippy::disallowed_methods)] */\n/// #[allow(clippy::style)]\npub(super) fn spawn_recorded() {}\n";
    assert_eq!(read(untimed, in_a_comment), (vec![], vec![]));

    let twice = "#[expect(clippy::disallowed_methods)]\n#[cfg(unix)]\nfn spawn_recorded() {}\n#[expect(clippy::disallowed_methods)]\n#[cfg(windows)]\nfn spawn_recorded() {}\n";
    let (_, offenders) = read(untimed, twice);
    assert!(
        offenders.len() == 1 && offenders[0].contains("more than once"),
        "{offenders:#?}"
    );

    let unlisted = "#[expect(clippy::disallowed_methods)]\nfn spawn_recorded() {}\n";
    let (_, offenders) = read("crates/stage-upx/src/lib.rs", unlisted);
    assert!(
        offenders.len() == 1
            && offenders[0].contains("fn spawn_recorded spawns outside the recorded helpers"),
        "{offenders:#?}"
    );

    for (code, advice) in [
        (
            "#[allow(clippy::disallowed_methods)]\nfn f() {}\n",
            "names clippy::disallowed_methods",
        ),
        (
            "#[cfg_attr(not(test), expect(clippy::disallowed_methods))]\nfn f() {}\n",
            "names clippy::disallowed_methods",
        ),
        (
            "#![expect(clippy::disallowed_methods)]\n",
            "names clippy::disallowed_methods",
        ),
        (
            "#![allow(clippy::disallowed_methods, reason = \"x\")]\n",
            "allows spawns outside test code",
        ),
        (
            "spawn_attr!(clippy::disallowed_methods);\n",
            "named outside an attribute",
        ),
    ] {
        let (_, offenders) = read("crates/stage-upx/src/lib.rs", code);
        assert!(
            offenders.len() == 1 && offenders[0].contains(advice),
            "{code}: {offenders:#?}"
        );
    }
    for root in [
        "crates/core/src/test_helpers/mod.rs",
        "crates/xtask/src/main.rs",
    ] {
        assert_eq!(
            read(
                root,
                "#![allow(clippy::disallowed_methods, reason = \"x\")]\n"
            ),
            (vec![], vec![])
        );
    }
    assert_eq!(
        read(
            "crates/stage-upx/src/lib.rs",
            "#![cfg_attr(test, allow(clippy::disallowed_methods, reason = \"x\"))]\n"
        ),
        (vec![], vec![])
    );
}

/// A production allow or expect of a group that holds disallowed_methods
/// silences it, outer or inner, plain or under a `cfg_attr` that holds in a
/// production build; a reason's words and a test-only `cfg_attr` do not.
#[test]
fn a_group_that_holds_the_spawn_lint_is_reported_in_every_spelling() {
    use crate::test_helpers::test_sources::without_comments_or_literals as without_comments;
    let path = "crates/stage-upx/src/lib.rs";
    for attr in [
        "#[allow(clippy::style)]",
        "#[expect(clippy::style, reason = \"x\")]",
        "#[allow(clippy::all)]",
        "#[allow(warnings)]",
        "#![allow(clippy::style)]",
        "#![expect(warnings)]",
        "#[allow(dead_code, clippy :: all)]",
        "#[cfg_attr(feature = \"x\", allow(clippy::style))]",
        "#![cfg_attr(not(test), allow(warnings))]",
    ] {
        let code = format!(
            "{attr}\npub fn zz_probe_c() -> bool {{ std::process::Command::new(\"x\").status().is_ok() }}\n"
        );
        let (_, offenders) = spawn_exemptions(path, &without_comments(&code));
        assert!(
            offenders.len() == 1 && offenders[0].contains("through its group"),
            "{attr}: {offenders:#?}"
        );
    }
    for attr in [
        "#[allow(dead_code, reason = \"no warnings from clippy::all here\")]",
        "#[allow(clippy::style_lints_like_this)]",
        "#[deny(warnings)]",
        "#[cfg_attr(test, allow(warnings))]",
        "#![cfg_attr(test, allow(clippy::all))]",
        "// #[allow(clippy::style)]",
    ] {
        let (_, offenders) =
            spawn_exemptions(path, &without_comments(&format!("{attr}\nfn f() {{}}\n")));
        assert!(offenders.is_empty(), "{attr}: {offenders:#?}");
    }
}

/// The parsed clippy.toml check: the committed file passes, and an entry
/// commented out, moved under `disallowed-types`, missing its reason or
/// carrying `allow-invalid` is each reported.
#[test]
fn a_clippy_toml_that_lets_a_spawn_through_is_reported() {
    let entry =
        |path: &str| format!("    {{ path = \"{path}\", reason = \"use the recorder\" }},\n");
    let config = |skip: &str, extra: &str, tail: &str| {
        let mut text = String::from("disallowed-methods = [\n");
        for path in DISALLOWED_SPAWNS {
            if path == skip {
                text.push_str(&format!("#{}", entry(path)));
            } else {
                text.push_str(&entry(path));
            }
        }
        text.push_str(extra);
        text.push_str("]\n");
        text.push_str(tail);
        text
    };
    let committed = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../clippy.toml"),
    )
    .expect("read clippy.toml");
    assert_eq!(clippy_config_offenders(&committed), Vec::<String>::new());
    assert_eq!(
        clippy_config_offenders(&config("", "", "")),
        Vec::<String>::new()
    );
    let spawn = "tokio::process::Command::spawn";
    let commented = clippy_config_offenders(&config(spawn, "", ""));
    assert!(
        commented.len() == 1
            && commented[0].contains("no entry for `tokio::process::Command::spawn`"),
        "{commented:#?}"
    );
    let moved = clippy_config_offenders(&config(
        spawn,
        "",
        "disallowed-types = [ { path = \"tokio::process::Command::spawn\" } ]\n",
    ));
    assert!(
        moved.len() == 1 && moved[0].contains("no entry for `tokio::process::Command::spawn`"),
        "{moved:#?}"
    );
    let unreasoned = clippy_config_offenders(&config(
        spawn,
        "    { path = \"tokio::process::Command::spawn\" },\n",
        "",
    ));
    assert!(
        unreasoned.len() == 1 && unreasoned[0].contains("has no reason"),
        "{unreasoned:#?}"
    );
    let blank = clippy_config_offenders(&config(
        spawn,
        "    { path = \"tokio::process::Command::spawn\", reason = \" \" },\n",
        "",
    ));
    assert!(
        blank.len() == 1 && blank[0].contains("has no reason"),
        "{blank:#?}"
    );
    let invalid = clippy_config_offenders(&config(
        spawn,
        "    { path = \"tokio::process::Command::spawn\", reason = \"x\", allow-invalid = true },\n",
        "",
    ));
    assert!(
        invalid.len() == 1 && invalid[0].contains("allow-invalid"),
        "{invalid:#?}"
    );
    let misspelled = clippy_config_offenders(&config(
        spawn,
        "    { path = \"tokio::process::Comand::spawn\", reason = \"x\" },\n",
        "",
    ));
    assert!(
        misspelled.len() == 1 && misspelled[0].contains("no entry for"),
        "{misspelled:#?}"
    );
    let plain = clippy_config_offenders(&config(
        spawn,
        "    \"tokio::process::Command::spawn\",\n",
        "",
    ));
    assert!(
        plain.len() == 1
            && plain[0].contains("entry `tokio::process::Command::spawn` has no reason"),
        "{plain:#?}"
    );
    let more = clippy_config_offenders(&config(
        "",
        "    { path = \"std::env::set_var\", reason = \"use the scoped env helper\" },\n",
        "",
    ));
    assert_eq!(more, Vec::<String>::new());
}

/// A clippy config in a crate directory, in a directory between it and the
/// root, or a `.clippy.toml` at the root replaces the root `clippy.toml`; one
/// below a crate directory, which clippy never reads, is not reported.
#[test]
fn a_clippy_config_that_replaces_the_root_one_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let crates = ["crates/a", "crates/b", "crates/c"].map(|c| root.join(c));
    for krate in &crates {
        std::fs::create_dir_all(krate.join("src")).unwrap();
    }
    std::fs::write(root.join("clippy.toml"), "").unwrap();
    std::fs::write(root.join("crates/c/src/clippy.toml"), "").unwrap();
    assert_eq!(
        clippy_config_shadows(root, &crates),
        Vec::<String>::new(),
        "the root clippy.toml alone"
    );
    for shadow in [
        ".clippy.toml",
        "crates/clippy.toml",
        "crates/a/.clippy.toml",
        "crates/b/clippy.toml",
    ] {
        std::fs::write(root.join(shadow), "msrv = \"1.70\"\n").unwrap();
    }
    let found = clippy_config_shadows(root, &crates);
    let shown: Vec<&str> = found.iter().map(|f| f.split(':').next().unwrap()).collect();
    assert_eq!(
        shown,
        [
            ".clippy.toml",
            "crates/a/.clippy.toml",
            "crates/b/clippy.toml",
            "crates/clippy.toml"
        ],
        "{found:#?}"
    );
    assert!(
        found
            .iter()
            .all(|f| f.contains("in place of the root clippy.toml"))
    );
}

/// A Cargo lint table or a cargo config's rustflags that silence the spawn
/// lint, directly or through a group, are reported in every spelling; other
/// lints, other levels and other flags are not.
#[test]
fn a_lint_table_or_rustflags_that_silences_the_spawn_lint_is_reported() {
    for manifest in [
        "[lints.clippy]\nstyle = \"allow\"\n",
        "[lints.clippy]\nall = \"allow\"\n",
        "[lints.clippy]\ndisallowed_methods = \"allow\"\n",
        "[lints.clippy]\ndisallowed-methods = \"allow\"\n",
        "[lints.clippy]\n\"disallowed-methods\" = { level = \"allow\" }\n",
        "[lints.clippy]\ndisallowed_methods = { level = \"allow\", priority = 1 }\n",
        "[lints.rust]\nwarnings = \"allow\"\n",
        "[workspace.lints.clippy]\nstyle = \"allow\"\n",
        "[workspace]\nmembers = []\n[workspace.lints.clippy]\nall = { level = \"allow\" }\n",
    ] {
        let offenders = lint_table_offenders("crates/x/Cargo.toml", manifest);
        assert!(
            offenders.len() == 1 && offenders[0].contains("silences clippy::disallowed_methods"),
            "{manifest}: {offenders:#?}"
        );
    }
    for manifest in [
        "[lints.clippy]\nstyle = \"warn\"\ndisallowed_methods = \"deny\"\n",
        "[lints.clippy]\nneedless_return = \"allow\"\n",
        "[lints.clippy]\nneedless-return = \"allow\"\n",
        "[lints.rust]\ndead_code = \"allow\"\n",
        "[lints]\nworkspace = true\n",
        "[package]\nname = \"x\"\n# [lints.clippy]\n# style = \"allow\"\n",
        "[workspace.lints.clippy]\nall = { level = \"warn\", priority = -1 }\n",
    ] {
        let offenders = lint_table_offenders("crates/x/Cargo.toml", manifest);
        assert!(offenders.is_empty(), "{manifest}: {offenders:#?}");
    }
    for config in [
        "[build]\nrustflags = [\"-A\", \"clippy::style\"]\n",
        "[build]\nrustflags = [\"-Aclippy::all\"]\n",
        "[build]\nrustflags = \"-C opt-level=1 -A clippy::disallowed_methods\"\n",
        "[build]\nrustflags = [\"-A\", \"clippy::disallowed-methods\"]\n",
        "[build]\nrustflags = [\"-Aclippy::disallowed-methods\"]\n",
        "[env]\nCLIPPY_CONF_DIR = \"elsewhere\"\n",
        "[env]\nCLIPPY_ARGS = { value = \"-Aclippy::all\", force = true }\n",
        "[build]\nrustflags = [\"--allow\", \"warnings\"]\n",
        "[build]\nrustflags = [\"--allow=clippy::style\"]\n",
        "[build]\nrustflags = [\"--cap-lints\", \"warn\"]\n",
        "[build]\nrustflags = \"--cap-lints=allow\"\n",
        "[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-A\", \"clippy::all\"]\n",
        "[target.'cfg(unix)']\nrustflags = [\"--cap-lints\", \"allow\"]\n",
        "[build]\nrustflags = [\"--force-warn\", \"clippy::disallowed_methods\"]\n",
        "[build]\nrustflags = \"--force-warn=clippy::style\"\n",
        "[env]\nclippy_conf_dir = \"elsewhere\"\n",
        "[env]\nClippy_Args = \"-Aclippy::all\"\n",
        "[build]\nrustflags = [\"-Zcrate-attr=allow(clippy::disallowed_methods)\"]\n",
        "[build]\nrustflags = [\"-Z\", \"crate-attr=allow(clippy::all)\"]\n",
        "[target.'cfg(unix)']\nrustflags = \"-Zcrate-attr=allow(warnings)\"\n",
        "[env]\nRUSTC_BOOTSTRAP = \"1\"\n",
        "[env]\nrustc_bootstrap = { value = \"1\", force = true }\n",
        "[build]\nrustc-wrapper = \"wrap.sh\"\n",
        "[build]\nrustc-wrapper = \"sccache\"\n",
        "[build]\nrustc-workspace-wrapper = \"/x/wrap\"\n",
        "[build]\nrustflags = [\"@lint.args\"]\n",
        "[target.'cfg(unix)']\nrustflags = \"-C opt-level=1 @/etc/flags\"\n",
    ] {
        let offenders = rustflags_offenders(".cargo/config.toml", config, false);
        assert!(
            offenders.len() == 1 && offenders[0].contains("silences clippy::disallowed_methods"),
            "{config}: {offenders:#?}"
        );
    }
    let offenders = rustflags_offenders(
        ".cargo/config.toml",
        "[alias]\nlint = \"clippy --workspace -- -A clippy::all\"\nck = [\"clippy\"]\nq = \"--quiet clippy\"\nCLIPPY = \"check\"\nclippy = \"run -q --\"\n",
        false,
    );
    assert_eq!(
        offenders,
        [
            ".cargo/config.toml: [alias] CLIPPY replaces cargo clippy itself, so `cargo clippy` runs whatever the alias names; remove it",
            ".cargo/config.toml: [alias] ck runs clippy under another name, whose flags the workflow lint-flags check does not read; run cargo clippy by name",
            ".cargo/config.toml: [alias] clippy replaces cargo clippy itself, so `cargo clippy` runs whatever the alias names; remove it",
            ".cargo/config.toml: [alias] lint runs clippy under another name, whose flags the workflow lint-flags check does not read; run cargo clippy by name",
            ".cargo/config.toml: [alias] q runs clippy under another name, whose flags the workflow lint-flags check does not read; run cargo clippy by name",
        ]
    );
    for config in [
        "[build]\nrustflags = [\"-A\", \"dead_code\", \"-C\", \"codegen-units=1\"]\n",
        "[build]\nrustflags = [\"-D\", \"clippy::style\"]\n",
        "[target.x86_64-pc-windows-msvc]\nrustflags = [\"-C\", \"link-arg=/Brepro\"]\n",
        "# [build]\n# rustflags = [\"-A\", \"clippy::all\"]\n",
        "[env]\nRUSTFLAGS = \"x\"\n",
        "[build]\nrustflags = [\"-W\", \"warnings\"]\n",
        "[build]\nrustflags = [\"-W\", \"clippy::disallowed_methods\"]\n",
        "[alias]\nb = \"build --release\"\n",
        "[build]\nrustflags = [\"-Z\", \"threads=8\", \"-Zshare-generics=y\"]\n",
        "[env]\nRUSTC_LOG = \"info\"\n",
    ] {
        let offenders = rustflags_offenders(".cargo/config.toml", config, false);
        assert!(offenders.is_empty(), "{config}: {offenders:#?}");
    }
    // A host config may name sccache as its wrapper, by any path; another
    // wrapper is reported there too.
    for config in [
        "[build]\nrustc-wrapper = \"/usr/local/bin/sccache\"\n",
        "[build]\nrustc-wrapper = 'C:\\tools\\SCCACHE.exe'\n",
        "[build]\nrustc-wrapper = \"sccache\"\nrustc-workspace-wrapper = \"\"\n",
    ] {
        let offenders = rustflags_offenders("/home/u/.cargo/config.toml", config, true);
        assert!(offenders.is_empty(), "{config}: {offenders:#?}");
    }
    let offenders = rustflags_offenders(
        "/home/u/.cargo/config.toml",
        "[build]\nrustc-wrapper = \"/home/u/wrap.sh\"\n",
        true,
    );
    assert_eq!(
        offenders,
        [
            "/home/u/.cargo/config.toml: [build] rustc-wrapper = \"/home/u/wrap.sh\" runs clippy-driver through a wrapper that can append a flag which silences clippy::disallowed_methods; remove it"
        ]
    );
}

/// A legacy `.cargo/config` at the root, in a crate directory or between the
/// two is reported as its own finding, and every config on that path has its
/// rustflags read. Cargo also reads every config above the root and the one
/// under the cargo home, which are the host's: those are read too and shown
/// by their full path. A config below a crate directory, which cargo never
/// reads for it, is not.
#[test]
fn every_cargo_config_from_a_crate_up_to_the_root_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let root = dir.path().join("w");
    let crates = ["crates/a", "crates/b"].map(|c| root.join(c));
    for krate in &crates {
        std::fs::create_dir_all(krate.join("src/.cargo")).unwrap();
    }
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    let silencing = "[build]\nrustflags = [\"-A\", \"clippy::all\"]\n";
    std::fs::write(root.join(".cargo/config.toml"), "[build]\njobs = 4\n").unwrap();
    std::fs::write(root.join("crates/a/src/.cargo/config"), silencing).unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "[build]\nrustc-wrapper = \"/usr/local/bin/sccache\"\n",
    )
    .unwrap();
    // The temporary directories sit under the host's own directories (on
    // Windows under the user profile, whose `.cargo` is the cargo home), so
    // only what this test wrote is counted.
    let mine = [
        dir.path().canonicalize().unwrap(),
        home.path().canonicalize().unwrap(),
    ];
    let shown_mine = |path: &str| {
        !path.contains(':') && !path.starts_with('/')
            || mine
                .iter()
                .any(|m| path.starts_with(&m.display().to_string().replace('\\', "/")))
    };
    let read = |found: (std::collections::BTreeSet<std::path::PathBuf>, Vec<String>)| {
        let configs = found
            .0
            .iter()
            .filter(|c| mine.iter().any(|m| c.starts_with(m)))
            .count();
        let offenders: Vec<String> = found
            .1
            .into_iter()
            .filter(|f| shown_mine(f.split(": ").next().unwrap()))
            .collect();
        (configs, offenders)
    };
    let (configs, found) = read(cargo_config_offenders(&root, &crates, Some(home.path())));
    assert_eq!((configs, found.len()), (2, 0), "{found:#?}");

    let above = dir.path().canonicalize().unwrap().join(".cargo");
    std::fs::create_dir_all(&above).unwrap();
    std::fs::write(above.join("config.toml"), silencing).unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "[build]\nrustc-wrapper = \"wrap.sh\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("crates/.cargo")).unwrap();
    std::fs::create_dir_all(root.join("crates/b/.cargo")).unwrap();
    std::fs::write(root.join(".cargo/config"), "[build]\njobs = 4\n").unwrap();
    std::fs::write(root.join("crates/.cargo/config.toml"), silencing).unwrap();
    std::fs::write(root.join("crates/b/.cargo/config"), silencing).unwrap();
    let (configs, found) = read(cargo_config_offenders(&root, &crates, Some(home.path())));
    assert_eq!(configs, 6, "{found:#?}");
    let host_config = above
        .join("config.toml")
        .display()
        .to_string()
        .replace('\\', "/");
    let home_config = home
        .path()
        .canonicalize()
        .unwrap()
        .join("config.toml")
        .display()
        .to_string()
        .replace('\\', "/");
    let mut expected = vec![
        host_config.as_str(),
        ".cargo/config",
        "crates/.cargo/config.toml",
        "crates/b/.cargo/config",
        "crates/b/.cargo/config",
        home_config.as_str(),
    ];
    let mut shown: Vec<&str> = found
        .iter()
        .map(|f| f.split(": ").next().unwrap())
        .collect();
    shown.sort_unstable();
    expected.sort_unstable();
    assert_eq!(shown, expected, "{found:#?}");
    let of = |path: &str| -> Vec<&String> {
        found
            .iter()
            .filter(|f| f.starts_with(&format!("{path}: ")))
            .collect()
    };
    assert!(
        of(".cargo/config")[0]
            .contains("cargo reads this legacy config in place of a .cargo/config.toml")
    );
    assert!(
        of("crates/b/.cargo/config")
            .iter()
            .any(|f| f.contains("cargo reads this legacy config"))
    );
    assert!(
        of("crates/b/.cargo/config")
            .iter()
            .any(|f| f.contains("silences clippy::disallowed_methods"))
    );
    assert!(of(&host_config)[0].contains("rustflags `-A clippy::all` silences"));
    assert!(of(&home_config)[0].contains("[build] rustc-wrapper = \"wrap.sh\""));
}

/// The roots the scan holds to the test allow, `tests/<dir>/main.rs`
/// included, and the allow's spellings.
#[test]
fn every_crate_and_test_root_is_held_to_the_test_allow() {
    for root in [
        "/w/crates/core/src/lib.rs",
        "/w/crates/cli/src/main.rs",
        "/w/crates/cli/tests/integration.rs",
        "/w/crates/cli/tests/suite/main.rs",
    ] {
        assert!(is_target_root(root), "{root}");
    }
    for other in [
        "/w/crates/core/src/run/tests.rs",
        "/w/crates/cli/tests/suite/helpers.rs",
        "/w/crates/cli/tests/fixtures/x/main.rs/y.rs",
        "/w/crates/core/src/bin/lib.rs",
    ] {
        assert!(!is_target_root(other), "{other}");
    }
    let allow = "#![cfg_attr(test, allow(clippy::disallowed_methods, reason = \"x\"))]\n";
    assert!(root_allows_test_spawns("/w/crates/core/src/lib.rs", allow));
    assert!(!root_allows_test_spawns(
        "/w/crates/core/src/lib.rs",
        "fn main() {}\n"
    ));
    let plain = "#![allow(clippy::disallowed_methods, reason = \"x\")]\n";
    assert!(!root_allows_test_spawns("/w/crates/core/src/lib.rs", plain));
    assert!(root_allows_test_spawns(
        "/w/crates/xtask/src/main.rs",
        plain
    ));
}

/// The timeout watchdog's fallback for a child with no Job Object ends the
/// tree with `taskkill`, which is started as a recorded child: it waits for
/// the spawn gate, so an exit that holds the gate either finds it recorded or
/// leaves it never started.
#[cfg(windows)]
#[test]
fn the_watchdog_taskkill_fallback_waits_for_the_spawn_gate() {
    let mut child = Command::new("ping")
        .args(["-n", "60", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn ping");
    let tree = ChildTree {
        pid: child.id() as i32,
        job: None,
    };
    let gate = spawn_gate();
    let reaper = std::thread::spawn(move || tree.reap(0));
    std::thread::sleep(Duration::from_millis(500));
    let waited = !reaper.is_finished();
    let alive = matches!(child.try_wait(), Ok(None));
    drop(gate);
    reaper.join().expect("the reaper thread");
    assert!(
        waited,
        "taskkill started without waiting for the spawn gate"
    );
    assert!(alive, "the tree ended before the spawn gate was released");
    let status = child.wait().expect("wait for ping");
    assert!(
        !status.success(),
        "ping ran to its end instead of being ended by taskkill: {status:?}"
    );
}

/// Set by [`the_thread_holding_the_spawn_gate_for_good_starts_an_ending_tool_directly`]
/// for the probe it runs in a child process.
#[cfg(any(windows, all(unix, not(target_os = "linux"))))]
const SPAWN_GATE_PROBE: &str = "ANODIZER_SPAWN_GATE_PROBE";

/// The thread that holds the spawn gate for good starts the tool that ends
/// a child (`taskkill`, `ps`) directly: started through the gate it would
/// wait for a lock it holds itself, and the exit would hang. A thread
/// without the flag waits for the gate. The probe runs in a child process,
/// since a probe that waits for its own gate keeps it for good, and every
/// later test in this binary that starts a recorded child would wait too.
#[cfg(any(windows, all(unix, not(target_os = "linux"))))]
#[serial_test::serial(child_tree_registry)]
#[test]
fn the_thread_holding_the_spawn_gate_for_good_starts_an_ending_tool_directly() {
    let name = "run::tests::spawn_gate_held_for_good_probe";
    let mut probe = Command::new(std::env::current_exe().expect("the test binary"));
    probe
        .args([
            "--exact",
            name,
            "--ignored",
            "--test-threads=1",
            "--nocapture",
        ])
        .env(SPAWN_GATE_PROBE, "1");
    // The run helper ends the probe's whole tree at the deadline, so the
    // probe's own live child is not left running when the probe hangs.
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let output = run_capture_timeout(
        &mut probe,
        &log,
        "spawn gate probe",
        Duration::from_secs(30),
    )
    .unwrap_or_else(|e| {
        panic!(
            "the probe did not finish in 30s: a tool on the thread holding the spawn gate for good waited for its own gate ({e:#})\n{}",
            cap.all_messages()
                .into_iter()
                .map(|(_, line)| line)
                .collect::<Vec<_>>()
                .join("\n")
        )
    });
    let (out, err) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        output.status.success(),
        "the probe failed ({:?}):\n{out}{err}",
        output.status
    );
    assert!(
        out.contains("1 passed"),
        "the probe did not run:\n{out}{err}"
    );
}

/// Run by [`the_thread_holding_the_spawn_gate_for_good_starts_an_ending_tool_directly`]
/// in a child process; it does nothing anywhere else.
#[cfg(any(windows, all(unix, not(target_os = "linux"))))]
#[test]
#[ignore = "run in a child process by its outer test, which bounds it to 30 s"]
fn spawn_gate_held_for_good_probe() {
    use super::untimed::ending_tool_output;
    if std::env::var_os(SPAWN_GATE_PROBE).is_none() {
        return;
    }
    let mut child = Command::new(if cfg!(windows) { "ping" } else { "sleep" })
        .args(if cfg!(windows) {
            &["-n", "60", "127.0.0.1"][..]
        } else {
            &["60"][..]
        })
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn a live child");
    let pid = child.id();
    let tool = move || {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("tasklist");
            c.args(["/FI", &format!("PID eq {pid}"), "/NH"]);
            c
        } else {
            let mut c = Command::new("ps");
            c.args(["-A", "-o", "pid=", "-o", "ppid="]);
            c
        };
        ending_tool_output(&mut cmd)
    };
    let listed = std::thread::spawn(move || {
        let _gate = hold_the_spawn_gate_for_good();
        tool()
    })
    .join()
    .expect("the thread holding the gate for good")
    .expect("run the tool");
    let listing = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listing.split_whitespace().any(|w| w == pid.to_string()),
        "the tool did not list the live child {pid}: {listing}"
    );
    #[cfg(windows)]
    {
        let tree = ChildTree {
            pid: pid as i32,
            job: None,
        };
        std::thread::spawn(move || {
            let _gate = hold_the_spawn_gate_for_good();
            tree.reap(0);
        })
        .join()
        .expect("the thread running taskkill");
        let status = child.wait().expect("wait for ping");
        assert!(!status.success(), "taskkill did not end ping: {status:?}");
    }
    #[cfg(not(windows))]
    {
        let gate = spawn_gate();
        let waiting = std::thread::spawn(tool);
        std::thread::sleep(Duration::from_millis(500));
        let waited = !waiting.is_finished();
        drop(gate);
        waiting.join().expect("the tool thread").expect("run ps");
        assert!(waited, "ps started without waiting for the spawn gate");
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Whether `pid` is gone: no process, or one that has exited and waits only
/// to be reaped.
#[cfg(unix)]
fn process_gone(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        let after = &stat[stat.rfind(')').map_or(0, |at| at + 1)..];
        return after.split_whitespace().next() == Some("Z");
    }
    // Without /proc, kill(0) finds a zombie as well as a live process, so
    // ps tells them apart by its state. Reaping the zombie here would free
    // its pid while the untimed record still names it. An empty answer is
    // not taken as gone: ps prints nothing when it fails as well as when the
    // pid is free, so kill(0) decides.
    #[cfg(not(target_os = "linux"))]
    {
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .expect("run ps");
        if String::from_utf8_lossy(&state.stdout)
            .trim_start()
            .starts_with('Z')
        {
            return true;
        }
    }
    // SAFETY: signal 0 only checks that the pid exists.
    unsafe { libc::kill(pid as i32, 0) != 0 }
}

/// Wait up to `limit` for `pid` to be gone.
#[cfg(unix)]
fn wait_until_gone(pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if process_gone(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    process_gone(pid)
}

/// A recorded child that starts a 30 s `sleep` in the background and writes
/// its pid; returns the child and the sleep's pid.
#[cfg(unix)]
fn child_with_a_background_sleep(dir: &std::path::Path) -> (super::untimed::RecordedChild, u32) {
    use super::untimed::RecordedCommand as _;
    let pid_file = dir.join("sleep.pid");
    let child = sh(&format!(
        "sleep 30 & echo $! > '{}'; wait",
        pid_file.display()
    ))
    .recorded_spawn()
    .expect("spawn sh");
    let line = wait_for_line(&pid_file, Duration::from_secs(10)).expect("the sleep's pid");
    (child, line.trim().parse().expect("a pid"))
}

#[test]
#[cfg(unix)]
fn an_untimed_child_leads_its_own_group_off_the_terminal_foreground() {
    use super::untimed::RecordedCommand as _;
    let mut child = sh("sleep 30").recorded_spawn().expect("spawn sh");
    // SAFETY: `getpgid` and `getpgrp` read process attributes only.
    let (group, own) = unsafe { (libc::getpgid(child.id() as i32), libc::getpgrp()) };
    super::untimed::end_recorded(child.id());
    child.wait().expect("wait");
    if super::untimed::holds_terminal_foreground() {
        assert_eq!(
            group, own,
            "a child stays in the terminal's foreground group"
        );
    } else {
        assert_eq!(group, child.id() as i32, "a child leads a group of its own");
    }
}

#[test]
#[cfg(unix)]
fn ending_an_untimed_child_ends_the_processes_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, background) = child_with_a_background_sleep(dir.path());
    super::untimed::end_recorded(child.id());
    child.wait().expect("wait");
    assert!(
        wait_until_gone(background, Duration::from_secs(5)),
        "the background process {background} outlived its ended parent"
    );
}

#[test]
#[cfg(unix)]
fn the_process_table_finds_the_processes_below_a_child() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, background) = child_with_a_background_sleep(dir.path());
    let below = super::untimed::descendants(child.id());
    super::untimed::end_recorded(child.id());
    // SAFETY: a signal to a pid this test started.
    unsafe {
        libc::kill(background as i32, libc::SIGKILL);
    }
    child.wait().expect("wait");
    assert!(below.contains(&background), "{background} not in {below:?}");
    assert!(!below.contains(&child.id()));
}

/// A child that exits while a process it started still holds its pipes.
/// Leading a group of its own, it stays recorded through the drain window,
/// so an exit inside the window ends that process through the group, whose
/// id the system keeps while any member lives. In anodizer's group (a
/// terminal's foreground) its record leaves at the reap, since a reaped pid
/// may be handed to another process.
#[test]
#[cfg(unix)]
fn a_reaped_childs_group_is_ended_during_the_drain_window() {
    let dir = tempfile::tempdir().unwrap();
    let (shell_file, sleep_file) = (dir.path().join("sh.pid"), dir.path().join("sleep.pid"));
    // The shell exits at once; the background process it leaves holds
    // stdout, so the capture waits out the drain window after the shell is
    // reaped.
    let mut cmd = sh(&format!(
        "echo $$ > '{}'; sleep 4 & echo $! > '{}'; exit 0",
        shell_file.display(),
        sleep_file.display()
    ));
    let capture = std::thread::spawn(move || {
        let log = StageLogger::new("drain-record", Verbosity::Normal);
        run_capture(&mut cmd, &log, "drain-record").expect("capture");
    });
    let read_pid = |file: &std::path::Path| -> u32 {
        wait_for_line(file, Duration::from_secs(10))
            .expect("a pid file")
            .trim()
            .parse()
            .expect("a pid")
    };
    let (shell, background) = (read_pid(&shell_file), read_pid(&sleep_file));
    // SAFETY: signal 0 only checks that the pid exists; a reaped shell is
    // gone, a zombie still answers.
    let reaped = |pid: u32| unsafe { libc::kill(pid as i32, 0) != 0 };
    let deadline = Instant::now() + Duration::from_secs(3);
    while !reaped(shell) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(reaped(shell), "the shell was not reaped within 3s");
    let recorded_after_reap = super::untimed::recorded_pids().contains(&shell);
    if super::untimed::holds_terminal_foreground() {
        capture.join().expect("capture thread");
        assert!(
            !recorded_after_reap,
            "the reaped shell {shell} in anodizer's group was still recorded"
        );
        return;
    }
    assert!(
        recorded_after_reap,
        "the reaped shell {shell}, leader of its own group, left the record during the drain window"
    );
    super::untimed::end_recorded(shell);
    assert!(
        wait_until_gone(background, Duration::from_secs(3)),
        "the background process {background} outlived the end of its group"
    );
    capture.join().expect("capture thread");
    assert!(
        !super::untimed::recorded_pids().contains(&shell),
        "the shell {shell} stayed recorded after the capture returned"
    );
}

/// A recorded child dropped without a wait keeps running, as a dropped
/// `std::process::Child` does, and stays recorded, so the exit path still
/// ends it. The child closes its stdin, so the write fails the way a
/// signer's early exit from reading fails it.
#[test]
#[cfg(unix)]
fn a_child_dropped_without_a_wait_stays_recorded_until_the_exit_ends_it() {
    use super::untimed::RecordedCommand as _;
    use std::io::Write as _;
    let mut child = sh("exec 0<&-; exec sleep 30")
        .stdin(std::process::Stdio::piped())
        .recorded_spawn()
        .expect("spawn sh");
    let pid = child.id();
    let mut stdin = child.take_stdin().expect("piped stdin");
    let written = stdin.write_all(&vec![b'x'; 4 * pipe_capacity()]);
    assert!(written.is_err(), "the write to a closed stdin succeeded");
    drop(stdin);
    drop(child);
    assert!(
        super::untimed::recorded_pids().contains(&pid),
        "the dropped child {pid} left the record while it still runs"
    );
    super::untimed::end_recorded(pid);
    assert!(
        wait_until_gone(pid, Duration::from_secs(5)),
        "the dropped child {pid} outlived the exit path"
    );
}

/// Run by `an_untimed_child_reads_the_terminal_anodizer_holds` inside a
/// terminal, where this process is the foreground group.
#[test]
#[cfg(target_os = "linux")]
#[ignore = "run by its outer test under `script`, which gives it a terminal"]
fn untimed_child_terminal_probe() {
    use super::untimed::RecordedCommand as _;
    let out = std::env::var("ANODIZER_TTY_PROBE_OUT").expect("the outer test sets the file");
    assert!(
        super::untimed::holds_terminal_foreground(),
        "the probe runs in the terminal's foreground group"
    );
    let mut child = sh(&format!("read line </dev/tty && echo \"$line\" > '{out}'"))
        .recorded_spawn()
        .expect("spawn sh");
    // SAFETY: `getpgid` and `getpgrp` read process attributes only.
    let (group, own) = unsafe { (libc::getpgid(child.id() as i32), libc::getpgrp()) };
    assert_eq!(group, own, "the child shares the foreground group");
    assert!(child.wait().expect("wait").success());
}

/// A recorded child can read the terminal while anodizer is its foreground
/// group: a child in a group of its own would be stopped by `SIGTTIN`.
#[test]
#[cfg(target_os = "linux")]
fn an_untimed_child_reads_the_terminal_anodizer_holds() {
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("line");
    let exe = std::env::current_exe().unwrap();
    let probe = format!(
        "'{}' --exact run::tests::untimed_child_terminal_probe --ignored --test-threads=1",
        exe.display()
    );
    let mut script = Command::new("script")
        .args(["-qec", &probe, "/dev/null"])
        .env("ANODIZER_TTY_PROBE_OUT", &out)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("util-linux `script` gives the probe a terminal");
    let mut input = script.stdin.take().unwrap();
    input.write_all(b"from-the-terminal\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = script.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            script.kill().ok();
            panic!("the probe did not finish in 30s: a child outside the foreground group stops");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    drop(input);
    let output = script.wait_with_output().unwrap();
    assert!(
        status.success(),
        "probe failed: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        std::fs::read_to_string(&out).unwrap().trim(),
        "from-the-terminal"
    );
}
