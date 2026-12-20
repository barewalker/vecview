//! A socket other programs can steer the view through, so an editor in another pane (or another
//! terminal window) can keep vv on the page being edited.
//!
//! Each interactive vv listens on a socket whose name comes from the file it shows, so an editor
//! finds it by the file alone: no matter which terminal, multiplexer or pane vv runs in, as long as
//! both run on the same machine as the same user. `<hash>` is the FNV-1a 32-bit hash of the file's
//! canonical path (UTF-8; on Windows without the `\\?\` prefix) in 8 lowercase hex digits.
//!
//! - Unix: the socket `$XDG_RUNTIME_DIR/vecview/<hash>.sock` (else
//!   `<temp dir>/vecview-$USER/<hash>.sock`). A second vv on the same file takes the name over:
//!   the newest window is the one the reader just opened. On exit a vv removes the socket only if
//!   it is still its own.
//! - Windows: the named pipe `\\.\pipe\vecview-<user>-<hash>`. The first vv on a file keeps it
//!   (a pipe's name can't be taken over), and it goes away with that vv.
//!
//! The protocol is lines of text. One command so far: `page N` shows page N (1-based; a number
//! past the end shows the last page). Unknown lines are ignored. Nothing is sent back.

use std::io::BufRead;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::mpsc::Sender;

/// FNV-1a, 32 bits: small enough to write the same way in an editor's script (the nvim plugin
/// does), and collisions only matter between files open at the same time.
pub fn fnv1a32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// The hash naming the socket for `file` (which must exist, to be canonicalized).
fn file_hash(file: &Path) -> Option<String> {
    let canon = crate::canonicalize(file).ok()?;
    Some(format!(
        "{:08x}",
        fnv1a32(canon.to_string_lossy().as_bytes())
    ))
}

/// Read `page N` lines from one connection until it closes or the view is gone.
fn serve<M>(conn: impl std::io::Read, tx: &Sender<M>, make: fn(usize) -> M) {
    for line in std::io::BufReader::new(conn).lines() {
        let Ok(line) = line else { break };
        if let Some(n) = parse_page(&line) {
            if tx.send(make(n - 1)).is_err() {
                break;
            }
        }
    }
}

/// The socket for `file`.
#[cfg(unix)]
pub fn socket_path(file: &Path) -> Option<PathBuf> {
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d).join("vecview"),
        None => {
            let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
            std::env::temp_dir().join(format!("vecview-{user}"))
        }
    };
    Some(dir.join(format!("{}.sock", file_hash(file)?)))
}

/// The named pipe for `file`.
#[cfg(windows)]
pub fn socket_path(file: &Path) -> Option<String> {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    Some(format!(r"\\.\pipe\vecview-{user}-{}", file_hash(file)?))
}

/// A listening socket; dropping it removes the socket file if it is still this one.
#[cfg(unix)]
pub struct Control {
    path: PathBuf,
    ino: u64,
}

#[cfg(unix)]
impl Drop for Control {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.ino() == self.ino) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Start listening for `file`, turning each `page N` into `make(N - 1)` sent on `tx`. None when the
/// socket can't be made (no writable directory, say): vv then simply can't be steered.
#[cfg(unix)]
pub fn listen<M: Send + 'static>(
    file: &Path,
    tx: Sender<M>,
    make: fn(usize) -> M,
) -> Option<Control> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::os::unix::net::UnixListener;
    let path = socket_path(file)?;
    let dir = path.parent()?;
    // Private to the user: whoever can connect can turn the pages.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .ok()?;
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).ok()?;
    let ino = std::fs::symlink_metadata(&path).ok()?.ino();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let tx = tx.clone();
            std::thread::spawn(move || serve(stream, &tx, make));
        }
    });
    Some(Control { path, ino })
}

/// The pipe is listened on as long as vv runs; nothing to remove after it.
#[cfg(windows)]
pub struct Control;

/// Start listening for `file` (see the Unix version). None when another vv already has the pipe.
#[cfg(windows)]
pub fn listen<M: Send + 'static>(
    file: &Path,
    tx: Sender<M>,
    make: fn(usize) -> M,
) -> Option<Control> {
    let name: Vec<u16> = socket_path(file)?.encode_utf16().chain([0]).collect();
    // The first instance is made here, so that a pipe already held by another vv is noticed.
    let first = pipe::create(&name, true)?;
    std::thread::spawn(move || {
        let mut next = Some(first);
        loop {
            let Some(h) = next.take().or_else(|| pipe::create(&name, false)) else {
                return;
            };
            let Some(conn) = pipe::accept(h) else {
                continue;
            };
            let tx = tx.clone();
            std::thread::spawn(move || serve(conn, &tx, make));
        }
    });
    Some(Control)
}

#[cfg(windows)]
mod pipe {
    use std::fs::File;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    /// An instance of the pipe, not yet connected.
    pub struct Instance(HANDLE);
    // SAFETY: a pipe handle may be used from any thread; each Instance is used by one at a time.
    unsafe impl Send for Instance {}

    /// A new instance of the pipe `name` (NUL-terminated UTF-16). With the default security, only
    /// the user (and administrators and the system) may write to it: others can't turn the pages.
    pub fn create(name: &[u16], first: bool) -> Option<Instance> {
        let mode = PIPE_ACCESS_INBOUND
            | if first {
                FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                0
            };
        // SAFETY: `name` is NUL-terminated; the other arguments are plain values.
        let h = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                0,
                4096,
                0,
                std::ptr::null(),
            )
        };
        (h != INVALID_HANDLE_VALUE).then_some(Instance(h))
    }

    /// Wait for a client on `h`, and hand the connection over as a `File` to read.
    pub fn accept(Instance(h): Instance) -> Option<File> {
        // SAFETY: `h` is a pipe handle from `create`, owned here: closed or moved into the File.
        unsafe {
            if ConnectNamedPipe(h, std::ptr::null_mut()) == 0
                && GetLastError() != ERROR_PIPE_CONNECTED
            {
                CloseHandle(h);
                return None;
            }
            Some(File::from_raw_handle(h as RawHandle))
        }
    }
}

/// `page N` with N ≥ 1.
fn parse_page(line: &str) -> Option<usize> {
    let n: usize = line.trim().strip_prefix("page")?.trim().parse().ok()?;
    (n >= 1).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a32_matches_the_reference_values() {
        assert_eq!(fnv1a32(b""), 0x811c_9dc5);
        assert_eq!(fnv1a32(b"a"), 0xe40c_292c);
        assert_eq!(fnv1a32(b"foobar"), 0xbf9c_f968);
    }

    #[test]
    fn page_commands() {
        assert_eq!(parse_page("page 3"), Some(3));
        assert_eq!(parse_page("  page   12 \r"), Some(12));
        assert_eq!(parse_page("page 0"), None);
        assert_eq!(parse_page("page x"), None);
        assert_eq!(parse_page("zoom 3"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_page_command_reaches_the_view() {
        let dir = std::env::temp_dir().join(format!("vv-control-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("doc.typ");
        std::fs::write(&file, "x").unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        let (tx, rx) = std::sync::mpsc::channel();
        let control = listen(&file, tx, |p| p).expect("listening");
        let path = socket_path(&file).unwrap();
        let mut s = std::os::unix::net::UnixStream::connect(&path).unwrap();
        std::io::Write::write_all(&mut s, b"page 4\n").unwrap();
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(2)), Ok(3));
        drop(control);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_page_command_reaches_the_view() {
        let dir = std::env::temp_dir().join(format!("vv-control-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("doc.typ");
        std::fs::write(&file, "x").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let _control = listen(&file, tx.clone(), |p| p).expect("listening");
        // A second vv on the same file gets no pipe.
        assert!(listen(&file, tx, |p| p).is_none());
        let path = socket_path(&file).unwrap();
        for n in [4usize, 2] {
            let mut s = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            std::io::Write::write_all(&mut s, format!("page {n}\n").as_bytes()).unwrap();
            assert_eq!(
                rx.recv_timeout(std::time::Duration::from_secs(2)),
                Ok(n - 1)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn the_hash_is_of_the_path_editors_see() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let file = dir.join(format!("vv-hash-{}.typ", std::process::id()));
        std::fs::write(&file, "x").unwrap();
        let plain = file
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_owned();
        assert!(!plain.starts_with('\\'));
        assert_eq!(
            file_hash(&file),
            Some(format!("{:08x}", fnv1a32(plain.as_bytes())))
        );
        let _ = std::fs::remove_file(&file);
    }
}
