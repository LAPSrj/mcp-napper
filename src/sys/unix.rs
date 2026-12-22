use super::report_unwatched;
use crate::manifest::CLIENT_PID_VAR;
use mio::unix::pipe::{self, Receiver, Sender};
use mio::unix::SourceFd;
use mio::{Interest, Registry, Token};
use std::ffi::CString;
use std::io::{self, ErrorKind, Read, Write};
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

pub type PipeReader = Receiver;
pub type PipeWriter = Sender;

/// Claude Code sends SIGKILL 500 ms after its first signal.
pub const SHUTDOWN_GRACE: Duration = Duration::from_millis(300);

pub fn client_pid() -> u32 {
    std::os::unix::process::parent_id()
}

pub fn tie_children_to_this_process() {}

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: libc::c_int) {
    let byte = 0u8;
    unsafe { libc::write(SIGNAL_PIPE.load(Ordering::Relaxed), (&raw const byte).cast(), 1) };
}

/// Makes the signals that end a session arrive as an event.
pub fn watch_signals(registry: &Registry, token: Token) -> io::Result<()> {
    let (sender, receiver) = pipe::new()?;
    let mut receiver = ManuallyDrop::new(receiver);
    registry.register(&mut *receiver, token, Interest::READABLE)?;
    SIGNAL_PIPE.store(sender.into_raw_fd(), Ordering::Relaxed);
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let handler = on_signal as extern "C" fn(libc::c_int);
        unsafe { libc::signal(signal, handler as libc::sighandler_t) };
    }
    Ok(())
}

/// One of this process's own streams, switched to non-blocking while it runs.
struct OwnStream {
    file: ManuallyDrop<std::fs::File>,
    flags: libc::c_int,
}

impl OwnStream {
    fn new(fd: libc::c_int, registry: &Registry, token: Token, interest: Interest) -> io::Result<OwnStream> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        match registry.register(&mut SourceFd(&fd), token, interest) {
            // epoll refuses regular files. They never block, so they don't need it.
            Err(e) if e.raw_os_error() != Some(libc::EPERM) => return Err(e),
            _ => {}
        }
        Ok(OwnStream { file: ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) }), flags })
    }
}

impl Drop for OwnStream {
    fn drop(&mut self) {
        // The setting is shared with whoever else has the stream open, such as a shell.
        unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_SETFL, self.flags) };
    }
}

pub struct Stdin(OwnStream);

impl Stdin {
    pub fn new(registry: &Registry, token: Token) -> io::Result<Stdin> {
        OwnStream::new(0, registry, token, Interest::READABLE).map(Stdin)
    }

    /// Adds what's available to `buf`. Returns true at the end of the input.
    pub fn read(&mut self, buf: &mut Vec<u8>) -> io::Result<bool> {
        match (&*self.0.file).read_to_end(buf) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e),
        }
    }
}

pub struct Stdout(OwnStream);

impl Stdout {
    pub fn new(registry: &Registry, token: Token) -> io::Result<Stdout> {
        OwnStream::new(1, registry, token, Interest::WRITABLE).map(Stdout)
    }
}

impl Write for Stdout {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        (&*self.0.file).write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reports changes in folders through a descriptor that can be waited on:
/// inotify on Linux and a second kqueue on macOS.
pub struct Watcher {
    events: OwnedFd,
    #[cfg(target_os = "linux")]
    watches: Vec<libc::c_int>,
    #[cfg(not(target_os = "linux"))]
    open: Vec<OwnedFd>,
}

#[cfg(target_os = "linux")]
impl Watcher {
    pub fn new(registry: &Registry, token: Token, _: &Stdin) -> io::Result<Watcher> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let events = unsafe { OwnedFd::from_raw_fd(fd) };
        registry.register(&mut SourceFd(&fd), token, Interest::READABLE)?;
        Ok(Watcher { events, watches: Vec::new() })
    }

    /// A folder's events include writes to its files.
    pub fn set(&mut self, folders: &[PathBuf], _files: &[PathBuf]) {
        let fd = self.events.as_raw_fd();
        let mask = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_CLOSE_WRITE
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF
            | libc::IN_ONLYDIR;
        // Adding a folder again returns the same watch, or a new one if the
        // folder was replaced.
        let mut current = Vec::new();
        for folder in folders {
            let Ok(path) = CString::new(folder.as_os_str().as_bytes()) else { continue };
            match unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) } {
                -1 => report_unwatched(folder, io::Error::last_os_error()),
                watch => current.push(watch),
            }
        }
        for old in std::mem::replace(&mut self.watches, current) {
            if !self.watches.contains(&old) {
                unsafe { libc::inotify_rm_watch(fd, old) };
            }
        }
    }

    pub fn take_event(&mut self) -> bool {
        let mut buf = [0u8; 4096];
        let mut any = false;
        while unsafe { libc::read(self.events.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {
            any = true;
        }
        any
    }
}

#[cfg(not(target_os = "linux"))]
impl Watcher {
    pub fn new(registry: &Registry, token: Token, _: &Stdin) -> io::Result<Watcher> {
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let events = unsafe { OwnedFd::from_raw_fd(fd) };
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        registry.register(&mut SourceFd(&fd), token, Interest::READABLE)?;
        Ok(Watcher { events, open: Vec::new() })
    }

    /// A folder reports files being added and removed, and a file reports writes.
    pub fn set(&mut self, folders: &[PathBuf], files: &[PathBuf]) {
        // Closing a descriptor also removes its events.
        self.open.clear();
        for path in folders.iter().chain(files) {
            let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else { continue };
            let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
            if fd < 0 {
                continue;
            }
            let mut change: libc::kevent = unsafe { std::mem::zeroed() };
            change.ident = fd as libc::uintptr_t;
            change.filter = libc::EVFILT_VNODE;
            change.flags = libc::EV_ADD | libc::EV_CLEAR;
            change.fflags = libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_DELETE | libc::NOTE_RENAME;
            self.open.push(unsafe { OwnedFd::from_raw_fd(fd) });
            let queue = self.events.as_raw_fd();
            if unsafe { libc::kevent(queue, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
                report_unwatched(path, io::Error::last_os_error());
            }
        }
    }

    pub fn take_event(&mut self) -> bool {
        let mut any = false;
        let no_wait = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        while unsafe { libc::kevent(self.events.as_raw_fd(), std::ptr::null(), 0, &mut event, 1, &no_wait) } > 0 {
            any = true;
        }
        any
    }
}

pub struct Spawned {
    pub process: Process,
    pub stdin: PipeWriter,
    pub stdout: PipeReader,
    pub stderr: PipeReader,
}

/// A child in its own process group, so that signals reach what it starts too.
pub struct Process(Child);

pub fn spawn(program: &Path, args: &[String], client_pid: u32) -> io::Result<Spawned> {
    let mut command = Command::new(program);
    command
        .args(args)
        .env(CLIENT_PID_VAR, client_pid.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    #[cfg(target_os = "linux")]
    unsafe {
        let wrapper = std::process::id();
        command.pre_exec(move || {
            // Covers the wrapper being killed, when it can't clean up.
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            if std::os::unix::process::parent_id() != wrapper {
                return Err(io::Error::from(ErrorKind::BrokenPipe));
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let stdin = Sender::from(child.stdin.take().unwrap());
    let stdout = Receiver::from(child.stdout.take().unwrap());
    let stderr = Receiver::from(child.stderr.take().unwrap());
    stdin.set_nonblocking(true)?;
    stdout.set_nonblocking(true)?;
    stderr.set_nonblocking(true)?;
    Ok(Spawned { process: Process(child), stdin, stdout, stderr })
}

impl Process {
    /// Leaves the exit status uncollected, so the process group's number can't
    /// be reused before kill_tree.
    pub fn has_exited(&mut self) -> bool {
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            libc::waitid(libc::P_PID, self.0.id() as libc::id_t, &mut info, options) != 0 || info.si_pid() != 0
        }
    }

    pub fn terminate_tree(&mut self) {
        unsafe { libc::killpg(self.0.id() as libc::pid_t, libc::SIGTERM) };
    }

    pub fn kill_tree(&mut self) {
        unsafe { libc::killpg(self.0.id() as libc::pid_t, libc::SIGKILL) };
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.0.wait()
    }
}
