//! Obsidia's own log file, `Logs/obsidia.log`. It is still there after the
//! window was closed.

use crate::clock;
use crate::firmware;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::mpsc::{channel, Sender};

/// Larger files are put aside; the one before that is deleted.
const LIMIT: u64 = 4 * 1024 * 1024;

pub struct Journal(Option<Sender<String>>);

impl Journal {
    /// Writes in the background: a slow drive must not block the window.
    pub fn open() -> Self {
        let (tx, rx) = channel::<String>();
        std::thread::spawn(move || {
            let Ok(dir) = firmware::log_dir() else { return };
            let Ok(mut file) = open(&dir.join("obsidia.log")) else {
                return;
            };
            for line in rx {
                let _ = writeln!(file, "{line}");
            }
        });
        Journal(Some(tx))
    }

    /// Keeps nothing.
    #[cfg(test)]
    pub fn none() -> Self {
        Journal(None)
    }

    pub fn write(&self, line: &str) {
        if let Some(tx) = &self.0 {
            let _ = tx.send(format!("{} {line}", clock::now()));
        }
    }
}

fn open(path: &Path) -> io::Result<File> {
    if fs::metadata(path).is_ok_and(|m| m.len() > LIMIT) {
        fs::rename(path, path.with_extension("old.log"))?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_does_not_grow_forever() {
        let dir = std::env::temp_dir().join(format!("obsidia-journal-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("obsidia.log");
        writeln!(open(&path).unwrap(), "one").unwrap();
        writeln!(open(&path).unwrap(), "two").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(LIMIT + 1)
            .unwrap();
        open(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        assert!(dir.join("obsidia.old.log").is_file());
        fs::remove_dir_all(dir).unwrap();
    }
}
