//! Children run with no timeout: the spawn path every production command
//! goes through ([`RecordedCommand`]), the record of each child while it
//! runs, and how those children are ended as anodizer exits.
//!
//! A child is recorded from its spawn, so a `--timeout` exit, a termination
//! signal or any other exit of the anodizer binary
//! ([`super::exit_ending_children`]) ends it together with the processes it
//! started. On Unix a child leading a process group of its own stays
//! recorded until its owner is done with it, even after a wait reaped it:
//! the system does not hand the group's id to another process while any
//! process of the group lives, so a process the child left running is still
//! ended through the group. A child in anodizer's group, and every child on
//! Windows, is ended through its pid, which the system may hand on once the
//! child is reaped, so its record goes at the reap.

use std::io;
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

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
    /// while it runs, also when the [`RecordedChild`] is dropped without a
    /// wait: like a dropped [`Child`], that leaves the process running, and
    /// an exit of anodizer still ends it.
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
            pid: child.id(),
            child: Some(child),
            record: Some(record),
        })
    }
}

/// A child started by [`RecordedCommand::recorded_spawn`].
///
/// A wait that reaps the child withdraws a record kept by pid at once, so a
/// pid the system hands to another process afterwards is never signalled. A
/// record kept by process group stays until the `RecordedChild` is dropped.
/// Dropped before any wait, the child keeps running and keeps its record
/// until it exits; [`RecordedChild::end`] ends it instead.
#[derive(Debug)]
pub struct RecordedChild {
    pid: u32,
    /// `None` only inside [`RecordedChild::wait_with_output`], which takes it.
    child: Option<Child>,
    /// `None` only once [`Drop`] has handed it to the children left running.
    record: Option<UntimedChild>,
}

impl RecordedChild {
    /// The child's pid.
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// Take the write end of the child's stdin, when it was set to
    /// `Stdio::piped()`. Dropping it closes the child's stdin.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.as_mut()?.stdin.take()
    }

    /// Wait for the child to exit, as [`Child::wait`].
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = match self.child.as_mut() {
            Some(child) => child.wait(),
            None => Err(io::Error::other("the child was already waited for")),
        };
        self.reaped();
        status
    }

    /// Whether the child has exited, as [`Child::try_wait`].
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = match self.child.as_mut() {
            Some(child) => child.try_wait()?,
            None => return Err(io::Error::other("the child was already waited for")),
        };
        if status.is_some() {
            self.reaped();
        }
        Ok(status)
    }

    /// Close stdin, read stdout and stderr to their end and wait for the
    /// child, as [`Child::wait_with_output`].
    pub fn wait_with_output(mut self) -> io::Result<Output> {
        let output = match self.child.take() {
            Some(child) => child.wait_with_output(),
            None => Err(io::Error::other("the child was already waited for")),
        };
        self.reaped();
        output
    }

    /// End the child and the processes it started, as an exit of anodizer
    /// ends them (`SIGTERM` to its group or its tree on Unix, `taskkill /T
    /// /F` on Windows), then kill the child itself, as [`Child::kill`], and
    /// wait for it. For an error path that must not leave the child running,
    /// such as a failed write to its stdin.
    pub fn end(&mut self) -> io::Result<ExitStatus> {
        if let Some(record) = &self.record {
            record.end();
        }
        if let Some(child) = self.child.as_mut() {
            // An error here means the child already exited; the wait below
            // reaps it either way.
            let _ = child.kill();
        }
        self.wait()
    }

    fn reaped(&mut self) {
        if let Some(record) = self.record.as_mut() {
            record.reaped();
        }
    }
}

impl Drop for RecordedChild {
    /// A child dropped before any wait keeps running, as a dropped [`Child`]
    /// does. Its handle and its record are kept with the other children left
    /// running, so its pid stays its own and the exit path still ends it,
    /// until a later drop finds it exited and reaps it.
    fn drop(&mut self) {
        let unreaped = self.record.as_ref().is_some_and(|r| !r.reaped);
        if let (true, Some(child), Some(record)) = (unreaped, self.child.take(), self.record.take())
        {
            leave_running(child, record);
        }
    }
}

/// Children dropped before any wait, with their records. Each is reaped,
/// and its record withdrawn, the first time a later drop finds it exited.
static LEFT_RUNNING: Mutex<Vec<(Child, UntimedChild)>> = Mutex::new(Vec::new());

fn leave_running(mut child: Child, record: UntimedChild) {
    // Closed as a dropped `Child` closes them, so a child writing to a pipe
    // nobody reads gets `EPIPE` instead of blocking.
    drop((child.stdin.take(), child.stdout.take(), child.stderr.take()));
    let mut left = LEFT_RUNNING.lock().unwrap_or_else(|p| p.into_inner());
    left.retain_mut(|(child, _)| matches!(child.try_wait(), Ok(None)));
    left.push((child, record));
}

/// A recorded child: the serial that tells its record from a later one of
/// the same pid, its pid, and on Unix whether it leads a process group of
/// its own.
#[derive(Clone, Copy, Debug)]
struct Recorded {
    serial: u64,
    pid: u32,
    #[cfg_attr(not(unix), allow(dead_code, reason = "a Windows child has no group"))]
    own_group: bool,
}

/// Every child running with no timeout. Kept apart from the timed trees in
/// `process_tree`, which the timeout watchdog also reads.
static UNTIMED_CHILDREN: Mutex<Vec<Recorded>> = Mutex::new(Vec::new());

static NEXT_SERIAL: AtomicU64 = AtomicU64::new(0);

fn untimed_children() -> MutexGuard<'static, Vec<Recorded>> {
    UNTIMED_CHILDREN.lock().unwrap_or_else(|p| p.into_inner())
}

fn withdraw(serial: u64) {
    let mut children = untimed_children();
    if let Some(at) = children.iter().position(|c| c.serial == serial) {
        children.swap_remove(at);
    }
}

/// The pids recorded now, for a test that checks when a record goes away.
#[cfg(all(test, unix))]
pub(super) fn recorded_pids() -> Vec<u32> {
    untimed_children().iter().map(|c| c.pid).collect()
}

/// The record of one child, withdrawn when it is dropped, or at the reap
/// when the child is ended through its pid.
#[derive(Debug)]
pub(super) struct UntimedChild {
    serial: u64,
    own_group: bool,
    reaped: bool,
}

impl UntimedChild {
    /// Note that a wait reaped the child. A record kept by pid is withdrawn
    /// now; a record kept by process group stays until this value is dropped.
    pub(super) fn reaped(&mut self) {
        self.reaped = true;
        if !self.own_group {
            withdraw(self.serial);
        }
    }

    /// End the child as the exit path does, while it is still recorded.
    fn end(&self) {
        let child = untimed_children()
            .iter()
            .copied()
            .find(|c| c.serial == self.serial);
        if let Some(child) = child {
            end_child(child);
        }
    }
}

impl Drop for UntimedChild {
    fn drop(&mut self) {
        withdraw(self.serial);
    }
}

/// Spawn `cmd` with no timeout and record the child until the returned
/// record is dropped, or until [`UntimedChild::reaped`] for a child ended
/// through its pid.
///
/// On Unix the child leads a process group of its own, so the processes it
/// starts are ended with it, except while anodizer is the foreground process
/// group of its terminal: a process outside that group is stopped
/// (`SIGTTIN`) when it reads the terminal, which would hang a passphrase
/// prompt. There the child stays in anodizer's group, the terminal's Ctrl+C
/// reaches it and everything it started, and an exit ends it and the
/// processes found below it in the process table, until it is reaped.
#[expect(
    clippy::disallowed_methods,
    reason = "the recorder: it spawns under the gate and records the child"
)]
pub(super) fn spawn_recorded(cmd: &mut Command) -> io::Result<(Child, UntimedChild)> {
    let own_group = place_in_own_group(cmd);
    let _gate = spawn_gate();
    let child = cmd.spawn()?;
    let pid = child.id();
    let serial = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed);
    untimed_children().push(Recorded {
        serial,
        pid,
        own_group,
    });
    Ok((
        child,
        UntimedChild {
            serial,
            own_group,
            reaped: false,
        },
    ))
}

/// Run a short-lived tool that ends a child, reads the process table for
/// that (`taskkill`, `ps`), or puts back a version writeback as the run
/// ends (`git update-index`), and collect its output. Started through
/// `spawn_recorded`, so an exit while it runs ends it too, except on the
/// thread that took the spawn gate for good: that thread would wait for the
/// gate it holds, and no child can start after the tool, so the tool is
/// started directly.
pub fn ending_tool_output(cmd: &mut Command) -> io::Result<Output> {
    ending_tool_output_reading(cmd, Stdio::null())
}

/// [`ending_tool_output`] with `input` as the tool's stdin
/// (`git update-index --index-info`). The input is read from an unnamed
/// file the system removes once it is closed, so no thread has to write a pipe while the tool runs.
pub fn ending_tool_output_with_input(cmd: &mut Command, input: &[u8]) -> io::Result<Output> {
    use std::io::{Seek as _, Write as _};
    let mut file = tempfile::tempfile()?;
    file.write_all(input)?;
    file.rewind()?;
    ending_tool_output_reading(cmd, Stdio::from(file))
}

/// [`ending_tool_output`] for a tool that must not hold up an exit: its
/// output is dropped and it is ended at `limit`. Returns its exit status, or
/// `None` when the limit ended it.
pub fn ending_tool_within(cmd: &mut Command, limit: Duration) -> io::Result<Option<ExitStatus>> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let deadline = std::time::Instant::now() + limit;
    let mut child = EndingChild::start(cmd)?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if std::time::Instant::now() >= deadline {
            child.end();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The child of [`ending_tool_within`]: started directly on the thread that
/// holds the spawn gate for good, recorded on any other.
enum EndingChild {
    Direct(Child),
    Recorded(RecordedChild),
}

impl EndingChild {
    #[expect(
        clippy::disallowed_methods,
        reason = "on the thread that holds the spawn gate for good the tool starts directly, as no child can start after it"
    )]
    fn start(cmd: &mut Command) -> io::Result<Self> {
        if super::process_tree::holds_the_gate_for_good() {
            cmd.spawn().map(Self::Direct)
        } else {
            cmd.recorded_spawn().map(Self::Recorded)
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self {
            Self::Direct(child) => child.try_wait(),
            Self::Recorded(child) => child.try_wait(),
        }
    }

    fn end(&mut self) {
        match self {
            Self::Direct(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Self::Recorded(child) => {
                let _ = child.end();
            }
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "on the thread that holds the spawn gate for good the tool starts directly, as no child can start after it"
)]
fn ending_tool_output_reading(cmd: &mut Command, stdin: Stdio) -> io::Result<Output> {
    cmd.stdin(stdin);
    if super::process_tree::holds_the_gate_for_good() {
        cmd.output()
    } else {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.recorded_spawn()?.wait_with_output()
    }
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
            // SAFETY: `kill(2)` has no memory effects. A pid is recorded
            // only until its child is reaped. A group id stays recorded past
            // its leader's reap until the leader's owner returns (for a
            // `run_*` child, at most the 5 s pipe window), and the system
            // does not reuse it while any process of the group lives.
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

/// `(pid, parent pid)` for every process, read with `ps`.
#[cfg(all(unix, not(target_os = "linux")))]
fn process_table() -> Vec<(u32, u32)> {
    let Ok(out) = ending_tool_output(Command::new("ps").args(["-A", "-o", "pid=", "-o", "ppid="]))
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
