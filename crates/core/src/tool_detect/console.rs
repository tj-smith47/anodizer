//! The console's code pages, read and set through `kernel32`, and the
//! record of them every anodizer process on one console shares.
//!
//! The code page belongs to the console, so two anodizer processes on one
//! console each running a batch file would otherwise each record and put
//! back pages on their own: the first to finish put its page back under the
//! other's running batch file, and the last left the console at 65001. The
//! shared record is a small file in the temporary directory named after the
//! console, guarded by a named mutex of the same name. It holds the pages
//! the first process found and every process running a batch file now
//! (pid and creation time). A process adds itself before its first batch
//! file starts and takes itself out after its last one ends; the process
//! that leaves the list empty puts the pages back and removes the file.
//!
//! A process killed without running its exit path (Task Manager,
//! `TerminateProcess`) leaves its entry behind. Every reader drops the
//! entries of processes that have ended, so the last live process still
//! puts the pages back; when the killed process was the only one, the next
//! batch file on that console finds the list empty of live processes and
//! puts the recorded pages back before recording again.
//!
//! When the console cannot be named (no console window, a host process that
//! cannot be opened) or the mutex cannot be taken, the process records and
//! puts back the pages on its own, as one process at a time on a console
//! needs.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

type Handle = *mut c_void;

unsafe extern "system" {
    fn GetConsoleCP() -> u32;
    fn GetConsoleOutputCP() -> u32;
    fn SetConsoleCP(code_page: u32) -> i32;
    fn SetConsoleOutputCP(code_page: u32) -> i32;
    fn GetConsoleWindow() -> Handle;
    fn GetCurrentProcess() -> Handle;
    fn GetCurrentProcessId() -> u32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn GetProcessTimes(
        process: Handle,
        creation: *mut u64,
        exit: *mut u64,
        kernel: *mut u64,
        user: *mut u64,
    ) -> i32;
    fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
    fn CreateMutexW(attributes: *const c_void, initial_owner: i32, name: *const u16) -> Handle;
    fn ReleaseMutex(mutex: Handle) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetWindowThreadProcessId(window: Handle, pid: *mut u32) -> u32;
}

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_ABANDONED: u32 = 0x80;
const STILL_RUNNING: u32 = 0x102;
/// How long a process waits for another to finish reading or writing the
/// record; each holds it only for a file read and write.
const RECORD_WAIT_MS: u32 = 10_000;

/// The input and output code pages now, or `None` when this process has no
/// console (both calls return 0 then).
pub(super) fn current() -> Option<(u32, u32)> {
    // SAFETY: neither call takes an argument; 0 means no console.
    let (input, output) = unsafe { (GetConsoleCP(), GetConsoleOutputCP()) };
    (input != 0 && output != 0).then_some((input, output))
}

/// Set the input and output code pages.
pub(super) fn set(input: u32, output: u32) {
    // SAFETY: setting code pages the console reported; a failure leaves the
    // console as the script left it.
    unsafe {
        let _ = SetConsoleCP(input);
        let _ = SetConsoleOutputCP(output);
    }
}

/// How this process holds the console now: not at all, through the shared
/// record, or on its own.
static HELD: AtomicU8 = AtomicU8::new(NOT_HELD);
const NOT_HELD: u8 = 0;
const HELD_SHARED: u8 = 1;
const HELD_ALONE: u8 = 2;

/// The pages recorded by a process holding the console on its own.
static ALONE_PAGES: OnceLock<Option<(u32, u32)>> = OnceLock::new();

/// Called before this process's first running batch file starts.
pub(super) fn enter() {
    let shared = shared_record().is_some_and(|record| {
        record.update(|state| {
            state.entries.retain(|entry| entry.is_alive());
            if state.entries.is_empty() {
                match state.pages {
                    // A process killed while its batch file ran left this.
                    Some((input, output)) => set(input, output),
                    None => state.pages = current(),
                }
            }
            state.entries.push(Entry::this_process());
        })
    });
    if shared {
        HELD.store(HELD_SHARED, Ordering::SeqCst);
    } else {
        ALONE_PAGES.get_or_init(current);
        HELD.store(HELD_ALONE, Ordering::SeqCst);
    }
}

/// Called after this process's last running batch file has ended, and on
/// the exit path; does nothing when this process does not hold the console.
pub(super) fn leave() {
    match HELD.swap(NOT_HELD, Ordering::SeqCst) {
        HELD_SHARED => {
            if let Some(record) = shared_record() {
                let me = Entry::this_process();
                let _ = record.update(|state| {
                    state
                        .entries
                        .retain(|entry| *entry != me && entry.is_alive());
                    if state.entries.is_empty()
                        && let Some((input, output)) = state.pages.take()
                    {
                        set(input, output);
                    }
                });
            }
        }
        HELD_ALONE => {
            if let Some(Some((input, output))) = ALONE_PAGES.get() {
                set(*input, *output);
            }
        }
        _ => {}
    }
}

/// One process running a batch file on the console.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    pid: u32,
    created: u64,
}

impl Entry {
    fn this_process() -> Self {
        // SAFETY: the pseudo handle of this process needs no closing.
        let (pid, created) = unsafe { (GetCurrentProcessId(), creation_time(GetCurrentProcess())) };
        Entry {
            pid,
            created: created.unwrap_or(0),
        }
    }

    /// The process is still running and is the one recorded, not a later
    /// one handed the same pid.
    fn is_alive(&self) -> bool {
        // SAFETY: the handle is checked, read and closed here.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, self.pid);
            if process.is_null() {
                return false;
            }
            let alive = WaitForSingleObject(process, 0) == STILL_RUNNING
                && creation_time(process) == Some(self.created);
            CloseHandle(process);
            alive
        }
    }
}

/// The creation time of `process`.
///
/// # Safety
/// `process` is a live handle with query access.
unsafe fn creation_time(process: Handle) -> Option<u64> {
    let (mut created, mut exit, mut kernel, mut user) = (0, 0, 0, 0);
    // SAFETY: four valid out-pointers and a handle the caller vouches for.
    let ok = unsafe { GetProcessTimes(process, &mut created, &mut exit, &mut kernel, &mut user) };
    (ok != 0).then_some(created)
}

/// The shared record's contents.
#[derive(Debug, Default)]
struct State {
    pages: Option<(u32, u32)>,
    entries: Vec<Entry>,
}

impl State {
    /// `<input> <output>` on the first line (`-` when none is recorded),
    /// then `<pid> <creation time>` per line.
    fn parse(text: &str) -> Self {
        let mut lines = text.lines();
        let pages = lines.next().and_then(|line| {
            let (input, output) = line.split_once(' ')?;
            Some((input.parse().ok()?, output.parse().ok()?))
        });
        let entries = lines
            .filter_map(|line| {
                let (pid, created) = line.split_once(' ')?;
                Some(Entry {
                    pid: pid.parse().ok()?,
                    created: created.parse().ok()?,
                })
            })
            .collect();
        State { pages, entries }
    }

    fn render(&self) -> String {
        let mut text = match self.pages {
            Some((input, output)) => format!("{input} {output}\n"),
            None => "-\n".to_string(),
        };
        for entry in &self.entries {
            text.push_str(&format!("{} {}\n", entry.pid, entry.created));
        }
        text
    }
}

/// The named mutex and the file of this console's record.
struct Record {
    mutex: Handle,
    file: PathBuf,
}

/// The record of the console this process is attached to, opened once and
/// kept for the life of the process; `None` when the console cannot be
/// named.
fn shared_record() -> Option<&'static Record> {
    static RECORD: OnceLock<Option<Record>> = OnceLock::new();
    RECORD.get_or_init(open_record).as_ref()
}

/// The console is named by its window and the process hosting it (its pid
/// and creation time), so a window handle a later console is given names
/// another record.
fn open_record() -> Option<Record> {
    // SAFETY: each handle is checked before use and closed here.
    let name = unsafe {
        let window = GetConsoleWindow();
        if window.is_null() {
            return None;
        }
        let mut host = 0u32;
        GetWindowThreadProcessId(window, &mut host);
        if host == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, host);
        if process.is_null() {
            return None;
        }
        let created = creation_time(process);
        CloseHandle(process);
        format!(
            "anodizer-console-pages-{:x}-{host}-{}",
            window as usize, created?
        )
    };
    let wide: Vec<u16> = format!("Local\\{name}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: a NUL-terminated name and no security attributes.
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
    (!mutex.is_null()).then(|| Record {
        mutex,
        file: std::env::temp_dir().join(name),
    })
}

// SAFETY: the mutex handle is a kernel handle usable from any thread; each
// use takes and releases the mutex within one call on one thread.
unsafe impl Sync for Record {}
unsafe impl Send for Record {}

impl Record {
    /// Read the record under the mutex, change it with `change`, and write
    /// it back (or remove the file when no process is left in it). False
    /// when the mutex could not be taken or the file not written.
    fn update(&self, change: impl FnOnce(&mut State)) -> bool {
        // SAFETY: the mutex handle is open for the life of the process.
        let waited = unsafe { WaitForSingleObject(self.mutex, RECORD_WAIT_MS) };
        // An abandoned mutex belonged to a process that ended while holding
        // it; the record it may have half-written still parses line by line.
        if waited != WAIT_OBJECT_0 && waited != WAIT_ABANDONED {
            return false;
        }
        let mut state = std::fs::read_to_string(&self.file)
            .map(|text| State::parse(&text))
            .unwrap_or_default();
        change(&mut state);
        let written = if state.entries.is_empty() {
            !matches!(std::fs::remove_file(&self.file),
                Err(e) if e.kind() != std::io::ErrorKind::NotFound)
        } else {
            std::fs::write(&self.file, state.render()).is_ok()
        };
        // SAFETY: this thread owns the mutex since the wait above.
        unsafe { ReleaseMutex(self.mutex) };
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_reads_back_what_it_writes() {
        let state = State {
            pages: Some((437, 850)),
            entries: vec![
                Entry {
                    pid: 12,
                    created: 99,
                },
                Entry { pid: 7, created: 1 },
            ],
        };
        let back = State::parse(&state.render());
        assert_eq!(back.pages, Some((437, 850)));
        assert_eq!(back.entries, state.entries);
        assert_eq!(State::parse("-\n3 4\ngarbage\n").pages, None);
        assert_eq!(State::parse("-\n3 4\ngarbage\n").entries.len(), 1);
    }

    #[test]
    fn this_process_is_alive_and_an_ended_one_is_not() {
        let me = Entry::this_process();
        assert!(me.is_alive());
        assert!(
            !Entry {
                created: me.created + 1,
                ..me
            }
            .is_alive()
        );
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        drop(child);
        assert!(!Entry { pid, created: 0 }.is_alive());
    }
}
