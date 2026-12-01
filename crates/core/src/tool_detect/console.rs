//! The console's code pages, read and set through `kernel32`, and the
//! record of them every anodizer process on one console shares.
//!
//! The code page belongs to the console, so anodizer processes on one
//! console share one record of it: a small file in the user's local
//! application data folder named after the console, guarded by a named
//! mutex of the same name. It holds the pages found when the first process
//! entered and every process running a batch file now (pid and creation
//! time). A process enters before its first batch file starts and leaves
//! after its last one ends; the process that leaves the list empty puts the
//! pages back and removes the file.
//!
//! A process ended without its exit path (Task Manager, `TerminateProcess`)
//! leaves its entry behind. Every reader drops the entries of processes
//! that have ended, so the last live process still puts the pages back.
//! When the ended process was the only one, the next process to enter finds
//! no live entry: it puts the recorded pages back when the console is still
//! at 65001, and otherwise takes the console's pages as the user's.
//!
//! When the console cannot be named (no console window, a host process that
//! cannot be opened, no local application data folder) or the mutex cannot
//! be taken, the process records and puts back the pages on its own, as one
//! process at a time on a console needs.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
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
    fn GetLastError() -> u32;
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

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

/// `FOLDERID_LocalAppData`.
const LOCAL_APP_DATA: Guid = Guid {
    data1: 0xF1B3_2785,
    data2: 0x6FBA,
    data3: 0x4FCF,
    data4: [0x9D, 0x55, 0x7B, 0x8E, 0x7F, 0x15, 0x70, 0x91],
};

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHGetKnownFolderPath(id: *const Guid, flags: u32, token: Handle, path: *mut *mut u16)
    -> i32;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoTaskMemFree(memory: *mut c_void);
}

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_ABANDONED: u32 = 0x80;
const STILL_RUNNING: u32 = 0x102;
const ERROR_ACCESS_DENIED: u32 = 5;
/// The pages a batch file sets.
const UTF8: (u32, u32) = (65001, 65001);
/// How long a process waits for another to finish reading or writing the
/// record; each holds it only for a file read and write.
pub(super) const RECORD_WAIT_MS: u32 = 10_000;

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
    enter_with(shared_record());
}

fn enter_with(record: Option<&Record>) {
    let me = Entry::this_process();
    let shared = record.is_some_and(|record| {
        let mut restore = None;
        let written = record.update(|state| {
            restore = state.enter(me, current(), Entry::is_alive);
        });
        if let Some((input, output)) = restore {
            set(input, output);
        }
        written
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
/// A record it could not update keeps this process held, so the exit path
/// tries again.
pub(super) fn leave() {
    leave_with(shared_record());
}

fn leave_with(record: Option<&Record>) {
    match HELD.load(Ordering::SeqCst) {
        HELD_SHARED => {
            let me = Entry::this_process();
            let mut restore = None;
            let left = record.is_none_or(|record| {
                record.update(|state| restore = state.leave(me, Entry::is_alive))
            });
            if let Some((input, output)) = restore {
                set(input, output);
            }
            if left {
                HELD.store(NOT_HELD, Ordering::SeqCst);
            }
        }
        HELD_ALONE => {
            if let Some(Some((input, output))) = ALONE_PAGES.get() {
                set(*input, *output);
            }
            HELD.store(NOT_HELD, Ordering::SeqCst);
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
    /// one handed the same pid. A process this one may not open (another
    /// user's) counts as running, since its entry cannot be told stale.
    fn is_alive(&self) -> bool {
        // SAFETY: the handle is checked, read and closed here.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, self.pid);
            if process.is_null() {
                return open_failure_means_alive(GetLastError());
            }
            let alive = WaitForSingleObject(process, 0) == STILL_RUNNING
                && creation_time(process) == Some(self.created);
            CloseHandle(process);
            alive
        }
    }
}

/// Whether a process `OpenProcess` refused with `error` may still be
/// running: a refused access means it exists; any other failure (no such
/// pid) means it has ended.
fn open_failure_means_alive(error: u32) -> bool {
    error == ERROR_ACCESS_DENIED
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

    /// Add `me`, the console's pages being `now`, and return the pages to
    /// put back first. With no other live process in the list, recorded
    /// pages are put back only while the console is still at 65001 (a
    /// process ended mid-batch-file left it so); a console at any other
    /// page was set by the user since, and its pages are recorded instead.
    fn enter(
        &mut self,
        me: Entry,
        now: Option<(u32, u32)>,
        alive: impl Fn(&Entry) -> bool,
    ) -> Option<(u32, u32)> {
        self.entries.retain(|entry| *entry != me && alive(entry));
        let mut restore = None;
        if self.entries.is_empty() {
            match self.pages {
                Some(recorded) if now == Some(UTF8) => restore = Some(recorded),
                _ => self.pages = now,
            }
        }
        self.entries.push(me);
        restore
    }

    /// Take `me` out and return the pages to put back when no live process
    /// is left.
    fn leave(&mut self, me: Entry, alive: impl Fn(&Entry) -> bool) -> Option<(u32, u32)> {
        self.entries.retain(|entry| *entry != me && alive(entry));
        if self.entries.is_empty() {
            self.pages.take()
        } else {
            None
        }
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

/// The name of this process's console: its window and the process hosting
/// it (pid and creation time), so a window handle a later console is given
/// names another record. `None` when the console cannot be named.
fn console_name() -> Option<String> {
    // SAFETY: each handle is checked before use and closed here.
    unsafe {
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
        Some(format!(
            "anodizer-console-pages-{:x}-{host}-{}",
            window as usize, created?
        ))
    }
}

/// The folder holding the records: under the user's local application
/// data folder, which every process of the user resolves alike whatever
/// its `TEMP` or `TMP`.
fn record_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;
    let mut path: *mut u16 = std::ptr::null_mut();
    // SAFETY: a valid folder id and out-pointer; the returned buffer is read
    // up to its NUL and freed once, also on failure as the call requires.
    let folder = unsafe {
        let status = SHGetKnownFolderPath(&LOCAL_APP_DATA, 0, std::ptr::null_mut(), &mut path);
        let folder = (status == 0 && !path.is_null()).then(|| {
            let len = (0..).take_while(|&i| *path.add(i) != 0).count();
            std::ffi::OsString::from_wide(std::slice::from_raw_parts(path, len))
        });
        CoTaskMemFree(path.cast());
        folder?
    };
    let dir = PathBuf::from(folder).join("anodizer").join("console-pages");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn open_record() -> Option<Record> {
    let name = console_name()?;
    let file = record_dir()?.join(&name);
    Record::open(&format!("Local\\{name}"), file)
}

// SAFETY: the mutex handle is a kernel handle the mutex calls accept from
// any thread.
unsafe impl Send for Record {}
// SAFETY: a shared `Record` only waits on and releases its mutex, each pair
// within one `update` call on one thread, and reads its path.
unsafe impl Sync for Record {}

impl Record {
    /// The mutex named `mutex_name` (unnamed when empty) and the record
    /// file `file`.
    fn open(mutex_name: &str, file: PathBuf) -> Option<Record> {
        let wide: Vec<u16> = mutex_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let name = if mutex_name.is_empty() {
            std::ptr::null()
        } else {
            wide.as_ptr()
        };
        // SAFETY: a NUL-terminated name (or none) and no security attributes.
        let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, name) };
        (!mutex.is_null()).then_some(Record { mutex, file })
    }

    /// Read the record under the mutex, change it with `change`, and write
    /// it back (or remove the file when no process is left in it). False
    /// when the mutex could not be taken or the file not written.
    fn update(&self, change: impl FnOnce(&mut State)) -> bool {
        // SAFETY: the mutex handle is open for the life of the record.
        let waited = unsafe { WaitForSingleObject(self.mutex, RECORD_WAIT_MS) };
        // An abandoned mutex belonged to a process that ended while holding
        // it; the file is always whole, since it is replaced by a rename.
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
            replace_record_file(&self.file, &state.render())
        };
        // SAFETY: this thread owns the mutex since the wait above.
        unsafe { ReleaseMutex(self.mutex) };
        written
    }
}

/// Write `text` to a file beside `file` and rename it over `file`, so a
/// process ended mid-write leaves the old record whole.
fn replace_record_file(file: &Path, text: &str) -> bool {
    let mut new = file.as_os_str().to_owned();
    new.push(".new");
    let new = PathBuf::from(new);
    std::fs::write(&new, text).is_ok() && std::fs::rename(&new, file).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Entry = Entry { pid: 7, created: 1 };
    const OTHER: Entry = Entry {
        pid: 12,
        created: 99,
    };

    #[test]
    fn the_record_reads_back_what_it_writes() {
        let state = State {
            pages: Some((437, 850)),
            entries: vec![OTHER, ME],
        };
        let back = State::parse(&state.render());
        assert_eq!(back.pages, Some((437, 850)));
        assert_eq!(back.entries, state.entries);
        assert_eq!(State::parse("-\n3 4\ngarbage\n").pages, None);
        assert_eq!(State::parse("-\n3 4\ngarbage\n").entries.len(), 1);
    }

    #[test]
    fn a_stale_record_is_put_back_only_over_a_console_left_at_65001() {
        let stale = || State {
            pages: Some((437, 437)),
            entries: vec![OTHER],
        };
        let ended = |_: &Entry| false;

        let mut state = stale();
        assert_eq!(state.enter(ME, Some(UTF8), ended), Some((437, 437)));
        assert_eq!(state.pages, Some((437, 437)));
        assert_eq!(state.entries, vec![ME]);

        let mut state = stale();
        assert_eq!(state.enter(ME, Some((850, 850)), ended), None);
        assert_eq!(state.pages, Some((850, 850)));

        // A live process in the list keeps the record as it is.
        let mut state = stale();
        assert_eq!(state.enter(ME, Some(UTF8), |_| true), None);
        assert_eq!(state.pages, Some((437, 437)));
        assert_eq!(state.entries, vec![OTHER, ME]);
    }

    #[test]
    fn entering_again_leaves_one_entry_of_this_process() {
        let mut state = State {
            pages: Some((437, 437)),
            entries: vec![ME, OTHER, ME],
        };
        state.enter(ME, Some(UTF8), |_| true);
        assert_eq!(state.entries, vec![OTHER, ME]);
        assert_eq!(state.leave(ME, |_| true), None);
        assert_eq!(state.entries, vec![OTHER]);
        assert_eq!(state.leave(ME, |_| false), Some((437, 437)));
    }

    #[test]
    fn a_failed_leave_keeps_the_process_held_so_the_exit_path_tries_again() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the file belongs: the record cannot be removed.
        let blocked = Record::open("", dir.path().to_path_buf()).unwrap();
        let file = dir.path().join("record");
        let me = Entry::this_process();
        std::fs::write(
            &file,
            State {
                pages: None,
                entries: vec![me],
            }
            .render(),
        )
        .unwrap();
        let record = Record::open("", file.clone()).unwrap();

        HELD.store(HELD_SHARED, Ordering::SeqCst);
        leave_with(Some(&blocked));
        assert_eq!(HELD.load(Ordering::SeqCst), HELD_SHARED);
        leave_with(Some(&record));
        assert_eq!(HELD.load(Ordering::SeqCst), NOT_HELD);
        assert!(!file.exists());
    }

    #[test]
    fn a_rewrite_replaces_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("record");
        std::fs::write(&file, "437 437\n1 2\n3 4\n5 6\n").unwrap();
        assert!(replace_record_file(&file, "-\n7 8\n"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "-\n7 8\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn this_process_is_alive_and_an_ended_one_is_not() {
        use std::os::windows::io::AsRawHandle as _;
        let me = Entry::this_process();
        assert!(me.is_alive());
        assert!(
            !Entry {
                created: me.created + 1,
                ..me
            }
            .is_alive()
        );
        let dir = tempfile::tempdir().unwrap();
        // `cmd /k` reads commands from its stdin, so it runs until the pipe
        // closes.
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/q", "/k"])
            .current_dir(dir.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // SAFETY: the child's own process handle, open until it is dropped.
        let created = unsafe { creation_time(child.as_raw_handle()) }.unwrap();
        let entry = Entry {
            pid: child.id(),
            created,
        };
        assert!(entry.is_alive());
        drop(child.stdin.take());
        child.wait().unwrap();
        drop(child);
        assert!(!entry.is_alive());
    }

    #[test]
    fn only_a_refused_open_counts_as_a_running_process() {
        assert!(open_failure_means_alive(ERROR_ACCESS_DENIED));
        // ERROR_INVALID_PARAMETER: no process has the pid.
        assert!(!open_failure_means_alive(87));
    }

    /// A process on a console names it, so two anodizer processes there
    /// share one record; a host where the lookup fails would fall back to a
    /// record per process.
    #[test]
    fn a_process_on_a_console_names_it() {
        if current().is_none() {
            eprintln!("skipping: no console");
            return;
        }
        assert!(console_name().is_some(), "the console could not be named");
        assert!(record_dir().is_some(), "no folder for the record");
    }
}
