//! File locks that hold across all running copies of Obsidia (windows and
//! command line), and across tools that outlive the program that started them.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::process::Stdio;

/// Released when dropped and when the process ends, however it ends.
pub struct FileLock(File);

impl FileLock {
    /// Locks `path` for one holder. `Ok(None)` if somebody else has it.
    pub fn exclusive(path: &Path) -> io::Result<Option<FileLock>> {
        open(path, true)
    }

    /// Locks `path` together with other shared holders. `Ok(None)` if
    /// somebody holds it exclusively.
    pub fn shared(path: &Path) -> io::Result<Option<FileLock>> {
        open(path, false)
    }

    /// Standard input for a child process: an empty file that keeps the lock
    /// until the child has ended, even if Obsidia is gone by then.
    pub fn stdin(&self) -> Stdio {
        self.0
            .try_clone()
            .map_or_else(|_| Stdio::null(), Stdio::from)
    }
}

#[cfg(unix)]
fn open(path: &Path, exclusive: bool) -> io::Result<Option<FileLock>> {
    use std::os::unix::fs::MetadataExt;

    loop {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let locked = if exclusive {
            fs2::FileExt::try_lock_exclusive(&file)
        } else {
            fs2::FileExt::try_lock_shared(&file)
        };
        match locked {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(e),
        }
        // The previous holder may have deleted the file in the meantime, then
        // the next one would lock a new file of the same name.
        let ours = file.metadata()?.ino();
        if std::fs::metadata(path).is_ok_and(|m| m.ino() == ours) {
            return Ok(Some(FileLock(file)));
        }
    }
}

/// Windows drops byte range locks when the locking process ends, even if a
/// child still has the file open. Share modes last as long as any handle.
#[cfg(windows)]
fn open(path: &Path, exclusive: bool) -> io::Result<Option<FileLock>> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    const ERROR_SHARING_VIOLATION: i32 = 32;

    let busy = |e: &io::Error| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION);
    if !path.exists() {
        match OpenOptions::new().append(true).create(true).open(path) {
            Err(e) if !busy(&e) => return Err(e),
            _ => {}
        }
    }
    let mut options = OpenOptions::new();
    options.read(true);
    if exclusive {
        options.write(true).share_mode(0);
    } else {
        options.share_mode(FILE_SHARE_READ);
    }
    match options.open(path) {
        Ok(file) => Ok(Some(FileLock(file))),
        Err(e) if busy(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("obsidia-{name}-{}.lock", std::process::id()))
    }

    #[test]
    fn exclusive_shuts_out_everybody() {
        let p = path("exclusive");
        let held = FileLock::exclusive(&p).unwrap().expect("free");
        assert!(FileLock::exclusive(&p).unwrap().is_none());
        assert!(FileLock::shared(&p).unwrap().is_none());
        drop(held);
        assert!(FileLock::exclusive(&p).unwrap().is_some());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn shared_holders_block_an_exclusive_one() {
        let p = path("shared");
        let a = FileLock::shared(&p).unwrap().expect("free");
        let b = FileLock::shared(&p).unwrap().expect("shared");
        assert!(FileLock::exclusive(&p).unwrap().is_none());
        drop((a, b));
        assert!(FileLock::exclusive(&p).unwrap().is_some());
        let _ = std::fs::remove_file(&p);
    }

    /// A restore goes on if Obsidia crashes: nobody else may touch the device
    /// as long as the tool is running.
    #[test]
    #[cfg(unix)]
    fn a_child_process_keeps_the_lock() {
        let p = path("child");
        let held = FileLock::exclusive(&p).unwrap().expect("free");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(held.stdin())
            .spawn()
            .unwrap();
        drop(held);
        assert!(FileLock::shared(&p).unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(FileLock::shared(&p).unwrap().is_some());
        let _ = std::fs::remove_file(&p);
    }
}
