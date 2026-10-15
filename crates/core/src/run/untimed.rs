//! Children run with no timeout: the spawn path every production command
//! goes through ([`RecordedCommand`]), the record of each child while it
//! runs, and how those children are ended as anodizer exits.
//!
//! A child is recorded from its spawn until it has been waited for, so a
//! `--timeout` exit, a termination signal or any other exit of the anodizer
//! binary ([`super::exit_ending_children`]) ends it together with the
//! processes it started.

use std::io;
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::{Mutex, MutexGuard};

use super::process_tree::spawn_gate;

/// Run a [`Command`] with its child recorded while it runs. Every production
/// spawn goes through these methods (or the `run_*` helpers), never
/// through `Command::output`, `Command::status` or `Command::spawn`, so the
/// exit paths can end every child anodizer started.
///
/// ```no_run
/// use anodizer_core::run::RecordedCommand as _;
///
/// let out = std::process::Command::new("git")
///     .args(["rev-parse", "HEAD"])
///     .recorded_output()?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub trait RecordedCommand {
    /// Run the command to completion and collect its output, as
    /// [`Command::output`] does for a command that sets none of its standard
    /// streams: stdin reads nothing, stdout and stderr are captured. A
    /// command that needs its own stdin, stdout or stderr uses
    /// [`RecordedCommand::recorded_spawn`] or
    /// [`RecordedCommand::recorded_status`].
    fn recorded_output(&mut self) -> io::Result<Output>;

    /// Run the command to completion and return its exit status, as
    /// [`Command::status`]: the standard streams the command does not set
    /// are inherited.
    fn recorded_status(&mut self) -> io::Result<ExitStatus>;

    /// Start the command, as [`Command::spawn`]. The child stays recorded
    /// until [`RecordedChild`] has waited for it.
    fn recorded_spawn(&mut self) -> io::Result<RecordedChild>;
}

impl RecordedCommand for Command {
    fn recorded_output(&mut self) -> io::Result<Output> {
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        self.recorded_spawn()?.wait_with_output()
    }

    fn recorded_status(&mut self) -> io::Result<ExitStatus> {
        self.recorded_spawn()?.wait()
    }

    fn recorded_spawn(&mut self) -> io::Result<RecordedChild> {
        let (child, record) = spawn_recorded(self)?;
        Ok(RecordedChild {
            child,
            record: Some(record),
        })
    }
}

/// A child started by [`RecordedCommand::recorded_spawn`]. Its record is
/// removed the moment a wait reaps it, so a pid the system hands to another
/// process afterwards is never signalled.
#[derive(Debug)]
pub struct RecordedChild {
    child: Child,
    record: Option<UntimedChild>,
}

impl RecordedChild {
    /// The child's pid.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Take the write end of the child's stdin, when it was set to
    /// `Stdio::piped()`. Dropping it closes the child's stdin.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Wait for the child to exit, as [`Child::wait`].
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait();
        self.record = None;
        status
    }

    /// Close stdin, read stdout and stderr to their end and wait for the
    /// child, as [`Child::wait_with_output`].
    pub fn wait_with_output(mut self) -> io::Result<Output> {
        let output = self.child.wait_with_output();
        self.record = None;
        output
    }
}

/// A recorded child: its pid, and on Unix whether it leads a process group
/// of its own.
#[derive(Clone, Copy, Debug)]
struct Recorded {
    pid: u32,
    #[cfg_attr(not(unix), allow(dead_code, reason = "a Windows child has no group"))]
    own_group: bool,
}

/// Every child running with no timeout. Kept apart from the timed trees in
/// `process_tree`, which the timeout watchdog also reads.
static UNTIMED_CHILDREN: Mutex<Vec<Recorded>> = Mutex::new(Vec::new());

fn untimed_children() -> MutexGuard<'static, Vec<Recorded>> {
    UNTIMED_CHILDREN.lock().unwrap_or_else(|p| p.into_inner())
}

/// The pids recorded now, for a test that checks when a record goes away.
#[cfg(all(test, unix))]
pub(super) fn recorded_pids() -> Vec<u32> {
    untimed_children().iter().map(|c| c.pid).collect()
}

/// The record of one running child, removed when it is dropped.
#[derive(Debug)]
pub(super) struct UntimedChild(u32);

impl Drop for UntimedChild {
    fn drop(&mut self) {
        let mut children = untimed_children();
        if let Some(at) = children.iter().position(|c| c.pid == self.0) {
            children.swap_remove(at);
        }
    }
}

/// Spawn `cmd` with no timeout and record the child until the returned
/// record is dropped, which the caller does as soon as it has reaped the
/// child.
///
/// On Unix the child leads a process group of its own, so the processes it
/// starts are ended with it, except while anodizer is the foreground process
/// group of its terminal: a process outside that group is stopped
/// (`SIGTTIN`) when it reads the terminal, which would hang a passphrase
/// prompt. There the child stays in anodizer's group, the terminal's Ctrl+C
/// reaches it and everything it started, and an exit ends it and the
/// processes found below it in the process table.
pub(super) fn spawn_recorded(cmd: &mut Command) -> io::Result<(Child, UntimedChild)> {
    let own_group = place_in_own_group(cmd);
    let _gate = spawn_gate();
    let child = cmd.spawn()?;
    let pid = child.id();
    untimed_children().push(Recorded { pid, own_group });
    Ok((child, UntimedChild(pid)))
}

#[cfg(unix)]
fn place_in_own_group(cmd: &mut Command) -> bool {
    use std::os::unix::process::CommandExt as _;
    if holds_terminal_foreground() {
        return false;
    }
    cmd.process_group(0);
    true
}

#[cfg(not(unix))]
fn place_in_own_group(_cmd: &mut Command) -> bool {
    false
}

/// Whether anodizer's process group is the foreground group of its
/// controlling terminal. Read at every spawn, since a shell's job control
/// can move anodizer between the foreground and the background.
#[cfg(unix)]
pub(super) fn holds_terminal_foreground() -> bool {
    // SAFETY: `open`, `tcgetpgrp`, `getpgrp` and `close` take no pointer but
    // the NUL-terminated path literal, and the fd opened here is closed here.
    unsafe {
        let fd = libc::open(
            c"/dev/tty".as_ptr(),
            libc::O_RDONLY | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return false;
        }
        let foreground = libc::tcgetpgrp(fd);
        libc::close(fd);
        foreground >= 0 && foreground == libc::getpgrp()
    }
}

/// End every child run with no timeout. On Unix a child leading its own
/// group gets `SIGTERM` on the whole group; a child in anodizer's group gets
/// it together with every process below it in the process table, read
/// before any of them is signalled. On Windows `taskkill /T /F` ends the
/// child's tree.
pub(super) fn end_untimed_children() {
    let children = untimed_children().clone();
    for child in children {
        end_child(child);
    }
}

/// End the recorded child `pid` alone, as [`end_untimed_children`] ends
/// each one, for a test that must not touch the children of other tests.
#[cfg(all(test, unix))]
pub(super) fn end_recorded(pid: u32) {
    let child = untimed_children().iter().copied().find(|c| c.pid == pid);
    if let Some(child) = child {
        end_child(child);
    }
}

fn end_child(child: Recorded) {
    #[cfg(unix)]
    {
        let targets: Vec<i32> = if child.own_group {
            vec![-(child.pid as i32)]
        } else {
            std::iter::once(child.pid)
                .chain(descendants(child.pid))
                .map(|pid| pid as i32)
                .collect()
        };
        for target in targets {
            // SAFETY: `kill(2)` has no memory effects; the pid or group is
            // recorded from its spawn until its child is reaped.
            unsafe {
                libc::kill(target, libc::SIGTERM);
            }
        }
    }
    #[cfg(windows)]
    super::process_tree::taskkill_tree(child.pid as i32);
    #[cfg(not(any(unix, windows)))]
    let _ = child;
}

/// Every process below `root` in the process table, from `/proc` on Linux
/// and from `ps` on other Unix hosts. A process that left the tree (its
/// parent exited first, or it started a session of its own) is not found.
#[cfg(unix)]
pub(super) fn descendants(root: u32) -> Vec<u32> {
    let table = process_table();
    let mut found = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for &(pid, ppid) in &table {
            if ppid == parent && pid != root && !found.contains(&pid) {
                found.push(pid);
                frontier.push(pid);
            }
        }
    }
    found
}

/// `(pid, parent pid)` for every process.
#[cfg(target_os = "linux")]
fn process_table() -> Vec<(u32, u32)> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            // The command name in parentheses may hold spaces or `)`, so the
            // fields are read from after its last `)`: state, then ppid.
            let after = &stat[stat.rfind(')')? + 1..];
            let ppid = after.split_whitespace().nth(1)?.parse().ok()?;
            Some((pid, ppid))
        })
        .collect()
}

/// `(pid, parent pid)` for every process. The exit path has taken the spawn
/// gate for good by now, so `ps` is started directly.
#[cfg(all(unix, not(target_os = "linux")))]
fn process_table() -> Vec<(u32, u32)> {
    let Ok(out) = Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
        })
        .collect()
}
