//! What differs between operating systems: pipes, signals, watching
//! folders, and stopping a process together with everything it started.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// A folder that was deleted in the meantime isn't a problem: its parent is
/// watched too.
fn report_unwatched(path: &std::path::Path, error: std::io::Error) {
    if error.kind() != std::io::ErrorKind::NotFound {
        eprintln!("mcp-napper: can't watch {}: {error}", path.display());
    }
}
