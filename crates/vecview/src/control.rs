//! A socket other programs can steer the view through, so an editor in another pane (or another
//! terminal window) can keep vv on the page being edited.
//!
//! Each interactive vv listens on a Unix socket whose name comes from the file it shows, so an
//! editor finds it by the file alone: no matter which terminal, multiplexer or pane vv runs in, as
//! long as both run on the same machine as the same user. The socket is
//! `$XDG_RUNTIME_DIR/vecview/<hash>.sock` (else `<temp dir>/vecview-$USER/<hash>.sock`), where
//! `<hash>` is the FNV-1a 32-bit hash of the file's canonical path in 8 lowercase hex digits.
//!
//! The protocol is lines of text. One command so far: `page N` shows page N (1-based; a number
//! past the end shows the last page). Unknown lines are ignored. Nothing is sent back.
//!
//! A second vv on the same file takes the name over: the newest window is the one the reader just
//! opened. On exit a vv removes the socket only if it is still its own.

use std::io::BufRead;
use std::path::{Path, PathBuf};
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

/// The socket for `file` (which must exist, to be canonicalized).
pub fn socket_path(file: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let canon = file.canonicalize().ok()?;
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d).join("vecview"),
        None => {
            let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
            std::env::temp_dir().join(format!("vecview-{user}"))
        }
    };
    Some(dir.join(format!(
        "{:08x}.sock",
        fnv1a32(canon.as_os_str().as_bytes())
    )))
}

/// A listening socket; dropping it removes the socket file if it is still this one.
pub struct Control {
    path: PathBuf,
    ino: u64,
}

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
            std::thread::spawn(move || {
                for line in std::io::BufReader::new(stream).lines() {
                    let Ok(line) = line else { break };
                    if let Some(n) = parse_page(&line) {
                        if tx.send(make(n - 1)).is_err() {
                            break;
                        }
                    }
                }
            });
        }
    });
    Some(Control { path, ino })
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
}
