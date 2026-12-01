//! Runs a test that reads the console code page on a console of its own.
//!
//! The code page belongs to the console, and every test process nextest
//! starts shares the one console it runs in. A test in another process that
//! runs a hook of several lines through `cmd.exe` switches that console to
//! 65001 while it runs, so a test reading the page there reads a page it
//! never set. Each such test re-runs itself in a child of the test binary
//! started with a new console, where no other test runs.
//!
//! ```no_run
//! #[test]
//! fn reads_the_console() {
//!     if anodizer_core::test_helpers::own_console::on_own_console(
//!         "tool_detect::tests::reads_the_console",
//!     ) {
//!         return;
//!     }
//!     // … the body, on a console no other test shares …
//! }
//! ```

/// The variable that tells the re-run child which test it is.
pub const OWN_CONSOLE_VAR: &str = "ANODIZER_TEST_OWN_CONSOLE";

/// True when the test named `test` (its full path in its test binary) has
/// run in a child on a new console and passed there; the caller then
/// returns. False in that child, where the caller runs its body, and off
/// Windows, where the caller runs its body in place.
///
/// The child runs `test` alone with `--exact`. Its output is printed when
/// it fails or when it did not run exactly one test, so a misspelled path
/// fails here instead of passing with nothing run.
pub fn on_own_console(test: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    if std::env::var(OWN_CONSOLE_VAR).as_deref() == Ok(test) {
        hide_console_window();
        return false;
    }
    run_on_new_console(test);
    true
}

#[cfg(windows)]
fn hide_console_window() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleWindow() -> *mut std::ffi::c_void;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn ShowWindow(window: *mut std::ffi::c_void, show: i32) -> i32;
    }
    const SW_HIDE: i32 = 0;
    // SAFETY: the console window of this process, or null when it has none.
    unsafe {
        let window = GetConsoleWindow();
        if !window.is_null() {
            ShowWindow(window, SW_HIDE);
        }
    }
}

#[cfg(not(windows))]
fn hide_console_window() {}

#[cfg(windows)]
fn run_on_new_console(test: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

    /// Ends the child however the test ends.
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let dir = tempfile::tempdir().expect("own_console: temp directory");
    let log_path = dir.path().join("child.log");
    let log = std::fs::File::create(&log_path).expect("own_console: child log");
    let mut child = Child(
        std::process::Command::new(std::env::current_exe().expect("own_console: test binary"))
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env(OWN_CONSOLE_VAR, test)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().expect("own_console: child log"))
            .stderr(log)
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn()
            .expect("own_console: start the test on a new console"),
    );
    let deadline = std::time::Instant::now() + CHILD_LIMIT;
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("own_console: wait for the child") {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            drop(child);
            let out = std::fs::read_to_string(&log_path).unwrap_or_default();
            panic!(
                "{test} did not finish on its own console within {}s and was killed:\n{out}",
                CHILD_LIMIT.as_secs()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let out = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(status.success(), "{test} failed on its own console:\n{out}");
    assert!(
        ran_exactly_one_test(&out),
        "{test} did not run exactly one test on its own console:\n{out}"
    );
}

/// How long the child may run: under the 180 s at which nextest ends the
/// calling test (`.config/nextest.toml`), so a hung child fails with its
/// output instead of a bare timeout.
#[cfg(windows)]
const CHILD_LIMIT: std::time::Duration = std::time::Duration::from_secs(150);

/// Whether the libtest summary of `out` reports one test passed. The child
/// runs with `--nocapture`, so the body's own output is in `out` too; only
/// the summary line is read.
#[cfg(any(windows, test))]
fn ran_exactly_one_test(out: &str) -> bool {
    out.lines()
        .any(|line| line.starts_with("test result: ok. 1 passed;"))
}

#[cfg(not(windows))]
fn run_on_new_console(_test: &str) {}

#[cfg(test)]
mod tests {
    use super::ran_exactly_one_test;

    #[test]
    fn only_the_summary_line_counts_the_tests_run() {
        assert!(ran_exactly_one_test(
            "running 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.01s\n"
        ));
        assert!(!ran_exactly_one_test(
            "the body printed 1 passed\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out\n"
        ));
        assert!(!ran_exactly_one_test(
            "test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
        ));
        assert!(!ran_exactly_one_test(
            "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
        ));
    }
}
