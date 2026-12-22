use super::report_unwatched;
use crate::manifest::CLIENT_PID_VAR;
use mio::windows::NamedPipe;
use mio::{Registry, Token, Waker};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, SetEvent, WaitForMultipleObjects, CREATE_NO_WINDOW, INFINITE,
};

pub type PipeReader = NamedPipe;
pub type PipeWriter = NamedPipe;

/// Claude Code ends the process tree 300 ms after it closes the input.
pub const SHUTDOWN_GRACE: Duration = Duration::from_millis(150);

pub fn client_pid() -> u32 {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return 0;
        }
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut parent = 0;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            if entry.th32ProcessID == std::process::id() {
                parent = entry.th32ParentProcessID;
                break;
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        parent
    }
}

/// A group of processes that ends when its last handle closes.
struct Job(OwnedHandle);

impl Job {
    fn new() -> io::Result<Job> {
        unsafe {
            let handle = CreateJobObjectW(null(), null());
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Job(OwnedHandle::from_raw_handle(handle));
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
            if SetInformationJobObject(handle, JobObjectExtendedLimitInformation, (&raw const limits).cast(), size) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }
}

/// Puts the wrapper itself in a job, which its children join when they start.
/// Windows closes the handle however the wrapper ends, and that ends them too.
pub fn tie_children_to_this_process() {
    if let Ok(job) = Job::new() {
        unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), GetCurrentProcess()) };
        std::mem::forget(job);
    }
}

/// Windows has no signal to handle: the client closes the input instead.
pub fn watch_signals(_: &Registry, _: Token) -> io::Result<()> {
    Ok(())
}

/// The input is read on its own thread, because Windows can only wait for a
/// pipe that was opened for it, and the client opened this one.
pub struct Stdin {
    chunks: Receiver<Vec<u8>>,
    /// A poll can only have one, so the watcher uses it too.
    waker: Arc<Waker>,
}

impl Stdin {
    pub fn new(registry: &Registry, token: Token) -> io::Result<Stdin> {
        let waker = Arc::new(Waker::new(registry, token)?);
        let stdin_waker = waker.clone();
        let (sender, chunks) = channel();
        std::thread::Builder::new().stack_size(64 * 1024).spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut chunk = vec![0; 16 * 1024];
            while let Ok(n @ 1..) = stdin.read(&mut chunk) {
                if sender.send(chunk[..n].to_vec()).is_err() {
                    return;
                }
                let _ = stdin_waker.wake();
            }
            drop(sender);
            let _ = stdin_waker.wake();
        })?;
        Ok(Stdin { chunks, waker })
    }

    /// Adds what's available to `buf`. Returns true at the end of the input.
    pub fn read(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
        loop {
            match self.chunks.try_recv() {
                Ok(chunk) => buf.extend_from_slice(&chunk),
                Err(TryRecvError::Empty) => return Ok(false),
                Err(TryRecvError::Disconnected) => return Ok(true),
            }
        }
    }
}

/// Writes wait until the client takes the bytes.
pub struct Stdout(File);

impl Stdout {
    pub fn new(_: &Registry, _: Token) -> io::Result<Stdout> {
        use std::os::windows::io::AsHandle;
        Ok(Stdout(File::from(io::stdout().as_handle().try_clone_to_owned()?)))
    }
}

impl Write for Stdout {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reports changes in folders. A thread waits for them, because they arrive as
/// handles, which a poll can't wait on.
pub struct Watcher {
    shared: Arc<Shared>,
}

struct Shared {
    changed: AtomicBool,
    /// The folders to watch, when the thread hasn't picked them up yet.
    next: Mutex<Option<Vec<PathBuf>>>,
    /// Signalled when `next` is set.
    update: OwnedHandle,
}

struct ChangeHandle(HANDLE);

impl Drop for ChangeHandle {
    fn drop(&mut self) {
        unsafe { FindCloseChangeNotification(self.0) };
    }
}

impl Watcher {
    pub fn new(_: &Registry, _: Token, stdin: &Stdin) -> io::Result<Watcher> {
        let event = unsafe { CreateEventW(null(), 0, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let update = unsafe { OwnedHandle::from_raw_handle(event) };
        let shared = Arc::new(Shared { changed: AtomicBool::new(false), next: Mutex::new(None), update });
        let (thread_shared, waker) = (shared.clone(), stdin.waker.clone());
        std::thread::Builder::new().stack_size(64 * 1024).spawn(move || wait_for_changes(&thread_shared, &waker))?;
        Ok(Watcher { shared })
    }

    /// A folder's events include writes to its files. Returns once the folders
    /// are being watched.
    pub fn set(&mut self, folders: &[PathBuf], _files: &[PathBuf]) {
        *self.shared.next.lock().unwrap() = Some(folders.to_vec());
        unsafe { SetEvent(self.shared.update.as_raw_handle()) };
        while self.shared.next.lock().unwrap().is_some() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn take_event(&mut self) -> bool {
        self.shared.changed.swap(false, Ordering::AcqRel)
    }
}

fn wait_for_changes(shared: &Shared, waker: &Waker) {
    let what = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE;
    let mut watched: Vec<(PathBuf, ChangeHandle)> = Vec::new();
    loop {
        let mut handles = vec![shared.update.as_raw_handle()];
        handles.extend(watched.iter().map(|(_, h)| h.0));
        let signalled = unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE) };
        if signalled == WAIT_FAILED {
            watched.clear();
            continue;
        }
        let i = (signalled - WAIT_OBJECT_0) as usize;
        if i > 0 {
            if unsafe { FindNextChangeNotification(watched[i - 1].1 .0) } == 0 {
                watched.remove(i - 1);
            }
            shared.changed.store(true, Ordering::Release);
            let _ = waker.wake();
            continue;
        }
        let mut next = shared.next.lock().unwrap();
        let Some(folders) = next.as_ref() else { continue };
        watched.retain(|(path, _)| folders.contains(path));
        for folder in folders {
            // One wait takes at most 64 handles.
            if watched.len() >= 63 || watched.iter().any(|(path, _)| path == folder) {
                continue;
            }
            let wide: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
            let handle = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 0, what) };
            if handle == INVALID_HANDLE_VALUE {
                report_unwatched(folder, io::Error::last_os_error());
            } else {
                watched.push((folder.clone(), ChangeHandle(handle)));
            }
        }
        *next = None;
    }
}

pub struct Spawned {
    pub process: Process,
    pub stdin: PipeWriter,
    pub stdout: PipeReader,
    pub stderr: PipeReader,
}

pub struct Process {
    child: Child,
    job: Job,
}

/// Creates a pipe and returns the wrapper's end, which it can wait on, and the
/// child's end, which works like any other pipe.
fn pipe() -> io::Result<(NamedPipe, File)> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let name = format!(r"\\.\pipe\mcp-napper-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
    let wide: Vec<u16> = OsStr::new(&name).encode_wide().chain([0]).collect();
    let mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED;
    let ours = unsafe {
        let handle = CreateNamedPipeW(wide.as_ptr(), mode, PIPE_REJECT_REMOTE_CLIENTS, 1, 65536, 65536, 0, null_mut());
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        NamedPipe::from_raw_handle(handle)
    };
    let theirs = File::options().read(true).write(true).open(&name)?;
    Ok((ours, theirs))
}

pub fn spawn(program: &Path, args: &[String], client_pid: u32) -> io::Result<Spawned> {
    let (stdin, child_stdin) = pipe()?;
    let (stdout, child_stdout) = pipe()?;
    let (stderr, child_stderr) = pipe()?;
    let job = Job::new()?;
    let child = Command::new(program)
        .args(args)
        .env(CLIENT_PID_VAR, client_pid.to_string())
        .stdin(Stdio::from(child_stdin))
        .stdout(Stdio::from(child_stdout))
        .stderr(Stdio::from(child_stderr))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    if unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), child.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Spawned { process: Process { child, job }, stdin, stdout, stderr })
}

impl Process {
    pub fn has_exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    /// Windows has no request to stop. Closing the input is the request.
    pub fn terminate_tree(&mut self) {}

    pub fn kill_tree(&mut self) {
        unsafe { TerminateJobObject(self.job.0.as_raw_handle(), 1) };
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }
}
