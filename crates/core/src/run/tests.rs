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
#[cfg(windows)]
fn cmd_c(script: &str) -> Command {
    let mut c = Command::new("cmd");
    c.arg("/c").arg(script);
    c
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
        chain.contains("exit code: 3"),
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
/// leaves a `ping` holding the child's stderr after `cmd` exits, and
/// `run_capture`, which has no timeout and so no Job Object reap, still
/// returns one window after the child exited.
#[test]
#[cfg(windows)]
fn a_grandchild_holding_the_pipes_ends_the_drain_after_the_window_windows() {
    let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
    let start = Instant::now();
    let out = run_capture(
        &mut cmd_c("start /b ping -n 30 127.0.0.1 >nul & echo started"),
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

/// Receivers of a `.status()` call that are HTTP responses, with the reason.
/// One counts only where the body binds that name to an HTTP answer
/// (`holds_an_http_answer`), so a `Command` bound to one of these names is
/// still reported.
const HTTP_RESPONSE_RECEIVERS: &[(&str, &str)] = &[
    ("resp", "a reqwest response"),
    ("response", "a reqwest response"),
    (
        "r",
        "a reqwest response in a match arm or closure over a send result",
    ),
    (
        "download",
        "a `crate::http::Download`, a reqwest response with its deadline",
    ),
];

/// A call that sends a request or starts a download, as a method
/// (`.send(`, `.download(`) or as a call of a function so named (`send(`).
const HTTP_SEND: &str = r"(?:\.\s*|\b)(?:send|download)\s*\(";

/// `body` as the spawn scan reads it: comments left out
/// (`test_sources::without_comments`) and the inside of every string and
/// char literal, raw strings included, replaced by spaces, so a word in a
/// message (`"send(1)"`) or a brace in `'{'` is not read as code.
fn scan_text(body: &str) -> String {
    let code = crate::test_helpers::test_sources::without_comments(body);
    let b = code.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        let ident_before = i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        if b[i] == b'\'' {
            // A lifetime has no closing quote and is stepped over as one byte.
            let len = if b.get(i + 1) == Some(&b'\\') {
                b.get(i + 3..)
                    .and_then(|rest| rest.iter().position(|&c| c == b'\''))
                    .map(|n| n + 4)
            } else {
                // A char literal holds one character, which may take up to
                // four bytes.
                (2..=5)
                    .find(|&n| b.get(i + n) == Some(&b'\'') && code.is_char_boundary(i + n))
                    .filter(|&n| code[i + 1..i + n].chars().count() == 1)
                    .map(|n| n + 1)
            };
            if let Some(len) = len {
                out[i + 1..i + len - 1].fill(b' ');
            }
            i += len.unwrap_or(1);
            continue;
        }
        let raw_from = match b[i] {
            b'r' if !ident_before => Some(i + 1),
            b'b' if !ident_before && b.get(i + 1) == Some(&b'r') => Some(i + 2),
            _ => None,
        };
        if let Some(mut j) = raw_from {
            let hashes = j;
            while b.get(j) == Some(&b'#') {
                j += 1;
            }
            if b.get(j) == Some(&b'"') {
                let close = format!("\"{}", "#".repeat(j - hashes));
                let end = code[j + 1..].find(&close).map_or(b.len(), |n| j + 1 + n);
                out[j + 1..end].fill(b' ');
                i = end + close.len();
                continue;
            }
        }
        if b[i] == b'"' {
            let mut j = i + 1;
            while j < b.len() && b[j] != b'"' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            let end = j.min(b.len());
            out[i + 1..end].fill(b' ');
            i = end + 1;
            continue;
        }
        i += 1;
    }
    String::from_utf8(out).expect("whole characters are blanked")
}

/// The offset of the `}` that closes the block holding `from`, or the end
/// of `code`.
fn block_end(code: &str, from: usize) -> usize {
    let mut depth = 0usize;
    for (at, c) in code[from..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => return from + at,
            '}' => depth -= 1,
            _ => {}
        }
    }
    code.len()
}

/// The offset of the first `{` after `from` outside brackets, or the end of
/// `code`.
fn block_open(code: &str, from: usize) -> usize {
    let mut brackets = 0usize;
    for (at, c) in code[from..].char_indices() {
        match c {
            '(' | '[' => brackets += 1,
            ')' | ']' => brackets = brackets.saturating_sub(1),
            '{' if brackets == 0 => return from + at,
            _ => {}
        }
    }
    code.len()
}

/// The offset of the `}` that closes the first block opened after `from`
/// outside brackets (the body of an `if let`, `while let` or `for`), or
/// the end of `code`.
fn block_after(code: &str, from: usize) -> usize {
    let open = block_open(code, from);
    if open < code.len() {
        block_end(code, open + 1)
    } else {
        code.len()
    }
}

/// Where the expression that starts at `from` ends: at a `,` or `;`
/// outside brackets, or at the bracket that closes one opened before
/// `from`. A closure body ends there.
fn expression_end(code: &str, from: usize) -> usize {
    let mut depth = 0usize;
    for (at, c) in code[from..].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' | ',' | ';' if depth == 0 => return from + at,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
    }
    code.len()
}

/// The last word of `text`.
fn last_word(text: &str) -> &str {
    text.trim_end()
        .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("")
}

/// The offset of the first non-blank character at or after `from`.
fn skip_blank(code: &str, from: usize) -> usize {
    let rest = &code[from..];
    from + rest.len() - rest.trim_start().len()
}

/// The arms of the `match` whose `{` is at `open`, each as (where the arm
/// starts, where its pattern ends: at a guard's `if` or at `=>`, where the
/// arm ends). An arm whose body is a block ends at the `}` that closes it,
/// with or without a `,` after it; any other arm ends at its `,` or at the
/// `}` of the `match`.
fn match_arms(code: &str, open: usize) -> Vec<(usize, usize, usize)> {
    use crate::test_helpers::test_sources::cached_regex;
    let mut arms = Vec::new();
    let mut at = open + 1;
    loop {
        at = skip_blank(code, at);
        while code[at..].starts_with(',') {
            at = skip_blank(code, at + 1);
        }
        if at >= code.len() || code[at..].starts_with('}') {
            return arms;
        }
        let mut depth = 0usize;
        let mut arrow = None;
        for (i, c) in code[at..].char_indices() {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' if depth == 0 => break,
                ')' | ']' | '}' => depth -= 1,
                '=' if depth == 0 && code[at + i..].starts_with("=>") => {
                    arrow = Some(at + i);
                    break;
                }
                _ => {}
            }
        }
        let Some(arrow) = arrow else {
            return arms;
        };
        let pattern_end = cached_regex(r"\bif\b")
            .find(&code[at..arrow])
            .map_or(arrow, |m| at + m.start());
        let body = skip_blank(code, arrow + 2);
        let (end, next) = if code[body..].starts_with('{') {
            let close = block_end(code, body + 1);
            (close, close + 1)
        } else {
            let end = expression_end(code, body);
            (end, end)
        };
        arms.push((at, pattern_end, end));
        if next >= code.len() {
            return arms;
        }
        at = next;
    }
}

/// The offset after the last `;` outside brackets between `from` and `to`,
/// or `from`: where a block's tail expression starts.
fn tail_start(code: &str, from: usize, to: usize) -> usize {
    let mut depth = 0usize;
    let mut tail = from;
    for (at, c) in code[from..to].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ';' if depth == 0 => tail = from + at + 1,
            _ => {}
        }
    }
    tail
}

/// Whether the value from `from` to `to` is an HTTP answer. It is decided
/// on its outermost expression:
///
/// - a block (`{ let resp = req.send()?; resp }`) by its tail expression;
/// - an `if` by the tail of every branch, so both must answer;
/// - a `match` by its scrutinee, when no arm builds a `Command`;
/// - a name, awaited or with `?` (`resp`, `fut.await`), by what the name
///   holds there, followed `depth` bindings deep;
/// - anything else by its call chain outside brackets, which must call
///   `send(` or `download(` (`c.get(u).send()?`, `req.send().with_context(…)?`),
///   so a send inside an argument (`mk_cmd(tx.send(1).is_ok())`) does not
///   count and a `Command` built inside the send's argument
///   (`c.send(retry(|| Command::new("x")))`) does not hide it.
fn value_answers(code: &str, from: usize, to: usize, depth: u8) -> bool {
    use crate::test_helpers::test_sources::cached_regex;
    let start = skip_blank(code, from);
    if start >= to {
        return false;
    }
    let text = code[start..to].trim_end();
    if text.starts_with('{') {
        let close = block_end(code, start + 1).min(to);
        return value_answers(code, tail_start(code, start + 1, close), close, depth);
    }
    if cached_regex(r"^if\b").is_match(text) {
        let mut at = start + 2;
        loop {
            let open = block_open(code, at);
            if open >= to {
                return false;
            }
            let close = block_end(code, open + 1);
            if !value_answers(code, tail_start(code, open + 1, close), close, depth) {
                return false;
            }
            let after = skip_blank(code, (close + 1).min(to));
            if !code[after..to].starts_with("else") {
                return false;
            }
            let branch = skip_blank(code, after + 4);
            if code[branch..to].starts_with('{') {
                let close = block_end(code, branch + 1);
                return value_answers(code, tail_start(code, branch + 1, close), close, depth);
            }
            at = branch + 2;
        }
    }
    if cached_regex(r"^match\b").is_match(text) {
        let open = block_open(code, start + 5);
        return open < to
            && value_answers(code, start + 5, open, depth)
            && !cached_regex(r"\bCommand\s*::\s*new\b").is_match(text);
    }
    if let Some(n) = cached_regex(r"^(\w+)(?:\s*\.\s*await)?\s*\??$").captures(text) {
        return depth > 0 && holds_an_http_answer(code, &n[1], start, depth - 1);
    }
    let mut outside = String::with_capacity(text.len());
    let mut brackets = 0usize;
    for c in text.chars() {
        match c {
            '(' | '[' | '{' => {
                if brackets == 0 {
                    outside.push(c);
                }
                brackets += 1;
            }
            ')' | ']' | '}' => {
                brackets = brackets.saturating_sub(1);
                if brackets == 0 {
                    outside.push(c);
                }
            }
            _ if brackets == 0 => outside.push(c),
            _ => {}
        }
    }
    cached_regex(HTTP_SEND).is_match(&outside)
}

/// Whether the statement whose value starts at `from` (after a `let … =`
/// or an assignment's `=`) binds an HTTP answer (`value_answers`), and the
/// offset where the statement ends.
fn statement_answers(code: &str, from: usize, depth: u8) -> (bool, usize) {
    let mut braces = 0usize;
    let mut end = code.len();
    for (at, c) in code[from..].char_indices() {
        match c {
            '{' => braces += 1,
            '}' | ';' if braces == 0 => {
                end = from + at;
                break;
            }
            '}' => braces -= 1,
            _ => {}
        }
    }
    (value_answers(code, from, end, depth), end)
}

/// Whether `code` (as `scan_text` returns it) holds an HTTP answer in
/// `name` at offset `at`. Of the bindings of `name` whose scope holds
/// `at`, the one that starts last decides:
///
/// - a parameter, typed `let` or closure argument (`name:` followed by a
///   type, not a `name::` path) is an answer when its type names `Response`
///   or `Download` (`resp: &reqwest::Response`, `|download: &Download|`);
/// - `let [mut] <name> = …` and an assignment `<name> = …` bind where the
///   statement ends, so the old binding is still read inside it, and are
///   an answer when the value is one (`value_answers`), so
///   `let resp; resp = req.send()?;` is one;
/// - a closure argument opens at a `|` after `(`, `,`, `=`, `{`, `&`, `;`,
///   `||`, `return` or `move`; untyped (`|resp|`, `|x, mut resp|`,
///   `|(_, r)|`) it is not an answer, unless it is the argument of a
///   `.map(` on a name holding one (`resp.map(|r| r.status())`);
/// - a match arm whose pattern holds the name anywhere before its guard
///   (`Some(resp) =>`, `(resp, _) =>`, `S { resp } =>`) is an answer only
///   as `Ok(<name>)` in a `match` whose scrutinee is one (`match req.send() {`,
///   `match resp {`, `match fut.await {`);
/// - the name in a `let`, `if let` or `while let` pattern is an answer only
///   as `Ok(<name>)` with a value that is one (`if let Ok(resp) =
///   req.send()`, `let Ok(resp) = req.send() else { … }`); anywhere else in
///   a pattern (`if let Some(resp) =`, `let (resp, _) =`, `for resp in`) it
///   is not.
///
/// A `let` holds to the end of its block, a closure argument to the end of
/// its expression, a match arm to the end of the arm (the `}` of a block
/// body, else its `,` or the end of the `match`), an `if let`, `while let`
/// or `for` binding to the end of the block that follows. A name a value
/// or a scrutinee reads is followed `depth` bindings deep.
fn holds_an_http_answer(code: &str, name: &str, at: usize, depth: u8) -> bool {
    use crate::test_helpers::test_sources::cached_regex;
    let word = cached_regex(format!(r"\b{name}\b"));
    let typed = cached_regex(format!(r"\b{name}\s*:[^:]"));
    let ok_only = cached_regex(format!(r"^Ok\s*\(\s*(?:mut\s+)?{name}\s*\)$"));
    // (start, end of scope, is an answer)
    let mut bindings: Vec<(usize, usize, bool)> = Vec::new();
    // (opening `|`, where the body starts, the argument list)
    let closures: Vec<(usize, usize, &str)> =
        cached_regex(r"(?:[(,={&;]|\|\||\breturn\b|\bmove)\s*(\|)([^|]*)\|")
            .captures_iter(code)
            .filter_map(|c| {
                let args = c.get(2)?;
                Some((c.get(1)?.start(), args.end() + 1, args.as_str()))
            })
            .collect();
    for c in cached_regex(format!(r"\b{name}\s*:([^:][^,)=;{{|]*)")).captures_iter(code) {
        let start = c.get(0).map_or(0, |m| m.start());
        let end = closures
            .iter()
            .find(|(open, body, _)| (*open..*body).contains(&start))
            .map_or_else(
                || block_end(code, start),
                |(_, body, _)| expression_end(code, *body),
            );
        bindings.push((
            start,
            end,
            cached_regex(r"\b(?:Response|Download)\b").is_match(&c[1]),
        ));
    }
    for (open, body, args) in &closures {
        if word.is_match(args) && !typed.is_match(args) {
            let answer = cached_regex(r"(\w+)\s*\.\s*map\s*\(\s*$")
                .captures(&code[..*open])
                .is_some_and(|r| depth > 0 && holds_an_http_answer(code, &r[1], *open, depth - 1));
            bindings.push((*open, expression_end(code, *body), answer));
        }
    }
    for m in cached_regex(format!(r"\blet\s+(?:mut\s+)?{name}\s*=")).find_iter(code) {
        let (answer, end) = statement_answers(code, m.end(), depth);
        bindings.push((end, block_end(code, m.start()), answer));
    }
    for c in cached_regex(format!(r"\b{name}\s*(=)[^=>]")).captures_iter(code) {
        let (Some(whole), Some(eq)) = (c.get(0), c.get(1)) else {
            continue;
        };
        let before = code[..whole.start()].trim_end();
        if before.ends_with('.') || matches!(last_word(before), "let" | "mut" | "ref") {
            continue;
        }
        let (answer, end) = statement_answers(code, eq.end(), depth);
        bindings.push((end, block_end(code, whole.start()), answer));
    }
    let plain = cached_regex(format!(r"^(?:mut\s+)?{name}\s*(?::|$)"));
    for c in cached_regex(r"\blet\s+([^=;]*?)\s*=").captures_iter(code) {
        let (Some(whole), Some(pattern)) = (c.get(0), c.get(1)) else {
            continue;
        };
        let Some(bound) = word.find(pattern.as_str()) else {
            continue;
        };
        if plain.is_match(pattern.as_str()) {
            continue;
        }
        let ok = ok_only.is_match(pattern.as_str().trim());
        let (end, answer) = if matches!(last_word(&code[..whole.start()]), "if" | "while") {
            let open = block_open(code, whole.end());
            (
                block_after(code, whole.end()),
                ok && value_answers(code, whole.end(), open, depth),
            )
        } else {
            let answer = ok && statement_answers(code, whole.end(), depth).0;
            (block_end(code, whole.start()), answer)
        };
        bindings.push((pattern.start() + bound.start(), end, answer));
    }
    for c in cached_regex(r"\bfor\s+([^{;]*?)\s+in\b").captures_iter(code) {
        let (Some(whole), Some(pattern)) = (c.get(0), c.get(1)) else {
            continue;
        };
        if let Some(bound) = word.find(pattern.as_str()) {
            bindings.push((
                pattern.start() + bound.start(),
                block_after(code, whole.end()),
                false,
            ));
        }
    }
    for m in cached_regex(r"\bmatch\b").find_iter(code) {
        let open = block_open(code, m.end());
        if open >= code.len() {
            continue;
        }
        for (start, pattern_end, end) in match_arms(code, open) {
            let pattern = &code[start..pattern_end];
            let Some(bound) = word.find(pattern) else {
                continue;
            };
            let answer =
                ok_only.is_match(pattern.trim()) && value_answers(code, m.end(), open, depth);
            bindings.push((start + bound.start(), end, answer));
        }
    }
    bindings
        .into_iter()
        .filter(|(start, end, _)| *start < at && at < *end)
        .max_by_key(|(start, _, _)| *start)
        .is_some_and(|(_, _, answer)| answer)
}

/// Whether the `.status()` call on `name` at `at` reads an HTTP answer. A
/// field (`self.response`) is judged on its own: it reads one only in a
/// function that returns a `StatusCode` and whose whole body is
/// `self.<name>.status()`, which a process status never is. A local or a
/// parameter reads one where it holds one (`holds_an_http_answer`).
fn reads_an_http_answer(code: &str, name: &str, at: usize) -> bool {
    use crate::test_helpers::test_sources::cached_regex;
    if code[..at].trim_end().ends_with('.') {
        return cached_regex(format!(
            r"(?s)^[^{{]*->\s*(?:\w+::)*StatusCode\s*\{{\s*self\s*\.\s*{name}\s*\.\s*status\s*\(\s*\)\s*\}}\s*$"
        ))
        .is_match(code);
    }
    holds_an_http_answer(code, name, at, 1)
}

/// The spawns in one function body that bypass the recorded path: every
/// `.output()`, `.spawn()` and `.status()` call with no argument, whatever
/// built its receiver, and `Command::output/status/spawn(` in UFCS form.
/// A `.status()` on an HTTP response (`HTTP_RESPONSE_RECEIVERS`) is not one.
/// Comments and the text of string and char literals are skipped.
fn unrecorded_spawns(body: &str) -> Vec<String> {
    use crate::test_helpers::test_sources::cached_regex;
    let code = scan_text(body);
    let mut found: Vec<String> = cached_regex(
        r"\.\s*(?:output|spawn)\s*\(\s*\)|\bCommand\s*::\s*(?:output|status|spawn)\s*\(",
    )
    .find_iter(&code)
    .map(|m| m.as_str().to_string())
    .collect();
    for captures in cached_regex(r"(\w*)\s*\.\s*status\s*\(\s*\)").captures_iter(&code) {
        let Some(receiver) = captures.get(1) else {
            continue;
        };
        let a_response = HTTP_RESPONSE_RECEIVERS
            .iter()
            .any(|(name, _)| *name == receiver.as_str())
            && reads_an_http_answer(&code, receiver.as_str(), receiver.start());
        if !a_response {
            found.push(format!("{}.status()", receiver.as_str()));
        }
    }
    found
}

#[test]
fn an_unrecorded_spawn_is_found_in_every_spelling() {
    let mut missed = Vec::new();
    let mut reported = Vec::new();
    for body in [
        "fn a() { let o = Command::new(\"git\").arg(\"x\").output(); }",
        "fn a() { let c = command(\"npm\")\n    .arg(\"x\")\n    .spawn()?; }",
        "fn a() { git_command().args([\"a\"])\n    .status()?; }",
        "fn a(cmd: &mut Command) { cmd.status() }",
        "fn a() { let mut probe = tool_detect::command(\"x\"); probe.arg(\"y\"); probe.status() }",
        "fn a(p: &mut std::process::Command) { p.status() }",
        "fn a() { let mut rm_cmd = x(); rm_cmd.status().ok(); }",
        "fn a() { std::process::Command::output(&mut c) }",
        "fn a() { run(|cmd| cmd.output()) }",
        "fn a() -> bool { std::process::Command::new(\"true\").arg(\"x\").status().is_ok() }",
        "fn a() -> bool { let mut p = mk(); p.status().is_ok() }",
        "fn a() { let mut p = npm_command(x); p.status() }",
        "fn a() { let mut r = mk(); r.status() }",
        "fn a() { let r = std::process::Command::new(\"x\"); r.status(); let s = client.get(u).send(); }",
        "fn a() { let response = mk(); response.status(); client.get(u).send()?; }",
        "fn a(d: Download) { let download = Command::new(\"x\"); download.status() }",
        "fn a() { client.get(u).send()?; match run(x) { Ok(resp) => resp.status(), Err(_) => 0 } }",
        "fn a() { client.get(u).send()?; run(|r| r.status()) }",
        "fn a() { let resp = client.get(u).send()?; let p = mk(); p.map(|r| r.status()) }",
        "fn a(&self) -> ExitStatus { self.response.status() }",
        "fn a() -> reqwest::StatusCode { let response = mk(); response.status() }",
        "fn a() { let resp = req.send()?; let resp = Command::new(\"x\"); resp.status(); }",
        "fn a() { let resp = req.send()?; { let resp = mk_cmd(); resp.status(); } }",
        "fn a() { f(|r: &Response| 1); let r = Command::new(\"x\"); r.status(); }",
        "fn a() { match c.get(u).send() { _ => 0 }; if let Ok(r) = mk_cmd() { r.status(); } }",
        "fn a() { match c.get(u).send() { Ok(x) => { if let Ok(r) = mk_cmd() { r.status(); } } _ => {} } }",
        "fn a() { use x::download::Download; let download = Command::new(\"x\"); download.status(); }",
        "fn a() { let r = Command::new(\"curl\").arg(\"send(1)\"); r.status(); }",
        "fn a() { let r = Command::new(r#\"curl send(1)\"#); r.status(); }",
        "fn a() { let r = { tx.send(1)?; Command::new(\"x\") }; r.status(); }",
        "fn a(&self) -> StatusCode { self.response.status().ok(); StatusCode::OK }",
        "fn a() { let resp = req.send()?; run(|resp| resp.status()) }",
        "fn a() { if x { let resp = req.send()?; } else { let resp = Command::new(\"x\"); resp.status(); } }",
        "fn a() { let resp = Command::new(\"x\"); if x { let resp = req.send()?; } resp.status(); }",
        "fn a() { let r = Command::new(\"x\"); match c.get(u).send() { Ok(r) => {} _ => {} } r.status(); }",
        "fn a() { let resp = c.send(); let r = Command::new(\"x\"); resp.map(|r| 1); r.status(); }",
        "fn a() { let r = Command::new(\"x\"); f(|r: &Response| 1); r.status(); }",
        "fn a() { let resp = req.send()?; run(|x, resp| resp.status()) }",
        "fn a() { let resp = req.send()?; run(|mut resp| resp.status()) }",
        "fn a() { let resp = req.send()?; for resp in cmds { resp.status(); } }",
        "fn a() { let resp = req.send()?; if let Some(resp) = cmd { resp.status(); } }",
        "fn a() { let r = req.send()?; cmds.iter_mut().for_each(|(_, r)| { r.status(); }) }",
        "fn a() { let resp = req.send()?; let (resp, _) = mk(); resp.status(); }",
        "fn a() { let resp = req.send()?; match cmd { Some(resp) => resp.status(), None => 0 } }",
        "fn a() { let r = Command::new(\"x\").arg(tx.send(1).is_ok().to_string()); r.status(); }",
        "fn a() { let resp = if tx.send(1).is_ok() { Command::new(\"x\") } else { Command::new(\"y\") }; resp.status(); }",
        "fn a() { let resp = req.send()?; let resp = Command::new(\"x\").arg(if c == '{' { \"a\" } else { \"b\" }); resp.status(); }",
        "fn a() { f(); // a \"quote\n Command::new(\"x\").status(); }",
        "fn a() { /* \" */ Command::new(\"y\").status(); }",
        "fn a() { let s = \"a\n// b\";\n Command::new(\"x\").status(); }",
        "fn a(&mut self) { let response = c.send()?; self.response.status(); }",
        "fn a() { let resp = req.send()?; if let Ok(resp) = mk_cmd() { resp.status(); } }",
        "fn a() { match c.get(u).send() { Ok(x) => 1, _ => if let Ok(r) = mk_cmd() { r.status() } else { 0 } } }",
        "fn a(r: Command) { match c.get(u).send() { Err(_) => { keep(Ok(r)); r.status() } _ => 0 } }",
        "fn a(r: Command) { match c.get(u).send() { Err(_) => { keep(Ok(r).map(|_| r.status())) } _ => 0 } }",
        "fn a(download: Command) { let t = x::download::Download::new(); download.status() }",
        "fn a() { let q = '\"'; Command::new(\"x\").status(); }",
        "fn a() { let resp = Command::new(\"x\"); match c.get(u).send() { Ok(resp) => { log(resp) } Err(_) => { resp.status(); } } }",
        "fn a() { let resp = req.send()?; f(x, &|resp| resp.status()) }",
        "fn a() { let resp = req.send()?; run({ |resp| resp.status() }) }",
        "fn a() { let resp = req.send()?; let f = x && |resp| resp.status(); }",
        "fn a() { let resp = req.send()?; f(|| { return |resp| resp.status() }) }",
        "fn a() { let resp = req.send()?; match cmd { (resp, _) => resp.status() } }",
        "fn a() { let resp = req.send()?; match cmd { S { resp } => resp.status(), _ => 0 } }",
        "fn a() { let r = mk_cmd(tx.send(1).is_ok()); r.status(); }",
        "fn a() { let resp = req.send()?; let resp; resp = Command::new(\"x\"); resp.status(); }",
        "fn a() { let r = match tx.send(1) { Ok(_) => Command::new(\"x\"), Err(_) => Command::new(\"y\") }; r.status(); }",
        "fn a() { let resp = if a { c.get(u).send()? } else { Command::new(\"x\") }; resp.status(); }",
        "fn a() { let resp = if a { Command::new(\"x\") } else { c.get(u).send()? }; resp.status(); }",
        "fn a() { let x = br\"\\\"; // \"\n Command::new(\"x\").status(); }",
        "fn a() { let x = br#\"a\"b\"#; // \"\n Command::new(\"x\").status(); }",
    ] {
        if unrecorded_spawns(body).is_empty() {
            missed.push(body);
        }
    }
    for body in [
        "fn a() { let resp = client.get(u).send()?; let s = resp.status(); }",
        "fn a(response: &reqwest::Response) { if !response.status().is_success() {} }",
        "fn a() { let r = client.get(u).send()?; let s = r.status(); }",
        "fn a(download: reqwest::Response) -> u16 { download.status().as_u16() }",
        "fn a() { let resp = self\n    .get(&path)\n    .send()\n    .with_context(|| x)?;\n    let status = resp.status(); }",
        "fn a() { let resp = match req.send() { Ok(r) => r, Err(e) => return e }; resp.status() }",
        "fn a() { match client.get(u).send() { Ok(resp) if resp.status().is_success() => 1, _ => 0 } }",
        "fn a() { let resp = client.patch(u).send(); match resp { Ok(r) => r.status(), Err(_) => 0 } }",
        "fn a(result: reqwest::Result<reqwest::blocking::Response>) { match result { Ok(resp) => resp.status() } }",
        "fn a() { let fut = send(attempt); async move { match fut.await { Ok(resp) => resp.status() } } }",
        "fn a() { retry_body(send, |resp: &reqwest::blocking::Response| (resp.status(), 1)) }",
        "fn a() { retry_body(send, |download: &crate::http::Download| download.status()) }",
        "fn a(resp: Option<&reqwest::Response>) -> u16 { resp.map(|r| r.status().as_u16()).unwrap_or(0) }",
        "fn a() { let download = client.download(req)?; let status = download.status(); }",
        "fn a() { retry(|_| match client\n    .get(format!(\"{base}/v2/userinfo\"))\n    .send()\n{\n    Err(e) => { if x { 1 } else { 2 } }\n    Ok(resp) => resp.status(),\n}) }",
        "fn status(&self) -> reqwest::StatusCode {\n    self.response.status()\n}",
        "fn a() { Command::new(\"true\").arg(\"x\").recorded_status()?; let mut p = mk(); p.recorded_status()?; }",
        "fn a() { cmd.recorded_output()?; c.recorded_status()?; c.recorded_spawn()?; }",
        "fn a() { std::thread::Builder::new().spawn(move || {}); s.spawn(|| 1); }",
        "fn a() { log.status(\"x\"); out.status.success(); }",
        "fn a() {\n    // cmd.output()\n}",
        "fn a<'b>(x: &'b str) { let q = '\"'; let resp = req.send()?; let s = resp.status(); }",
        "fn a() { let resp = req.send()?; log(\"x.output()\"); resp.status() }",
        "fn a() { let resp = c.send()?; let resp = if resp.status() == 401 { retry(resp) } else { resp }; }",
        "fn a() { if x { let resp = Command::new(\"x\"); } else { let resp = req.send()?; resp.status(); } }",
        "fn a() { let resp = { let resp = req.send()?; resp }; resp.status(); }",
        "fn a() { let resp = req.send()?; if x { let resp = mk_cmd(); } resp.status(); }",
        "fn a() { let resp = req.send()?; if let Some(resp) = cmd { } resp.status(); }",
        "fn a() { let resp = req.send()?; while let Some(resp) = it.next() { } resp.status(); }",
        "fn a() { let resp = req.send()?; for resp in cmds { } resp.status(); }",
        "fn a() { let resp = req.send()?; match x { Some(resp) => 1, None => resp.status() } }",
        "fn a() { let resp = req.send()?; match x { Some(resp) => { } None => { resp.status(); } } }",
        "fn a() { let resp; resp = req.send()?; resp.status(); }",
        "fn a() { let resp = c.post(u).json(&body_for_command(x)).send()?; resp.status(); }",
        "fn a() { let resp = c.send(retry(|| Command::new(\"x\")))?; resp.status(); }",
        "fn a() { if let Ok(resp) = req.send() { resp.status(); } }",
        "fn a() { let Ok(resp) = req.send() else { return }; resp.status(); }",
        "fn a() { let resp = if a { c.get(u).send()? } else if b { c.post(u).send()? } else { c.put(u).send()? }; resp.status(); }",
    ] {
        if !unrecorded_spawns(body).is_empty() {
            reported.push(body);
        }
    }
    assert!(missed.is_empty(), "not found: {missed:#?}");
    assert!(reported.is_empty(), "reported: {reported:#?}");
}

/// Every production `Command` that is run goes through
/// `RecordedCommand` (`recorded_output`, `recorded_status`,
/// `recorded_spawn`), `ShellCommand`'s recorded runners or a `run_*`
/// helper, so an exit of anodizer ends every child it started. The entries
/// below are the recorder and the code that runs after it has stopped every
/// later spawn.
#[test]
fn every_production_spawn_is_recorded() {
    use crate::test_helpers::test_sources::{cached_regex, production_corpus};
    const RECORDERS: &[(&str, &str, &str)] = &[
        (
            "core/src/run/untimed.rs",
            "spawn_recorded",
            "the recorder: it spawns under the gate and records the child",
        ),
        (
            "core/src/run/untimed.rs",
            "process_table",
            "reads the process table on a non-Linux Unix host after the exit path took the gate for good",
        ),
        (
            "core/src/run/exec.rs",
            "capture_inner",
            "spawns a timed child under the gate and records its tree",
        ),
        (
            "core/src/run/process_tree.rs",
            "taskkill_tree",
            "ends a child tree after the exit path took the gate for good",
        ),
    ];
    // Code that is not part of the anodizer binary.
    const OUTSIDE_THE_BINARY: &[(&str, &str)] = &[
        (
            "core/src/test_helpers/",
            "test scaffolding behind the test-helpers feature",
        ),
        (
            "xtask/src/",
            "the repository's build helper, which has no --timeout or exit to end children at",
        ),
    ];
    let name = cached_regex(r"\bfn\s+(\w+)");
    let mut offenders = Vec::new();
    let mut hits = vec![0usize; RECORDERS.len()];
    let mut scanned = 0usize;
    for source in production_corpus() {
        let path = source.path.display().to_string().replace('\\', "/");
        if OUTSIDE_THE_BINARY
            .iter()
            .any(|(dir, _)| path.contains(&format!("crates/{dir}")))
        {
            continue;
        }
        scanned += 1;
        for item in &source.items {
            for spawn in unrecorded_spawns(item) {
                offenders.push(format!("{path}: static or const item: {spawn}"));
            }
        }
        for body in &source.bodies {
            let spawns = unrecorded_spawns(body);
            if spawns.is_empty() {
                continue;
            }
            let function = name
                .captures(body)
                .map_or("?", |c| c.get(1).map_or("?", |m| m.as_str()));
            match RECORDERS
                .iter()
                .position(|(file, f, _)| path.ends_with(file) && *f == function)
            {
                Some(at) => hits[at] += 1,
                None => offenders.push(format!("{path}: fn {function}: {}", spawns.join(", "))),
            }
        }
    }
    assert!(scanned > 100, "the scan read {scanned} sources");
    assert!(
        offenders.is_empty(),
        "run these through anodizer_core::run::RecordedCommand or a run_* helper: {offenders:#?}"
    );
    for ((file, function, _), hits) in RECORDERS.iter().zip(&hits) {
        assert!(
            *hits > 0,
            "{file}: fn {function} spawns nothing; remove the entry"
        );
    }
    for (receiver, _) in HTTP_RESPONSE_RECEIVERS {
        let call = cached_regex(format!(r"\b{receiver}\s*\.\s*status\s*\(\s*\)"));
        let used = production_corpus().iter().any(|source| {
            source.bodies.iter().any(|body| {
                let code = scan_text(body);
                call.find_iter(&code)
                    .any(|at| reads_an_http_answer(&code, receiver, at.start()))
            })
        });
        assert!(
            used,
            "no response named `{receiver}` has its status read; remove the entry"
        );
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
