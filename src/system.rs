//! Programs of the operating system, and keeping the computer awake.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// A program that belongs to the operating system, without a console window.
/// On Windows it is started from the Windows folder, so a file of the same
/// name next to Obsidia or in a download folder is never run by mistake.
pub fn command(name: &str) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(locate(name));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null());
    cmd
}

fn locate(name: &str) -> PathBuf {
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let root = PathBuf::from(root);
        let system = root.join("System32");
        for dir in [
            system.clone(),
            system.join("WindowsPowerShell").join("v1.0"),
            root,
        ] {
            let path = dir.join(format!("{name}.exe"));
            if path.is_file() {
                return path;
            }
        }
    }
    PathBuf::from(name)
}

/// Opens a file or folder with the program the system uses for it. Returns
/// false if that is not possible.
pub fn open(path: &Path) -> bool {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    match command(program)
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => {
            reap(child);
            true
        }
        Err(_) => false,
    }
}

/// Collects the exit code in the background, so no zombie process is left.
pub fn reap(mut child: Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

/// Keeps the computer from going to sleep while alive.
pub struct KeepAwake {
    /// Linux and macOS: a system tool that does it. It ends by itself when
    /// Obsidia does, even after a crash.
    helper: Option<Child>,
}

impl KeepAwake {
    pub fn new() -> Self {
        #[cfg(windows)]
        // SAFETY: plain Win32 call without pointers; it affects this thread.
        unsafe {
            use windows_sys::Win32::System::Power::{
                SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
            };
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        }
        KeepAwake { helper: helper() }
    }
}

fn helper() -> Option<Child> {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut cmd = command("caffeinate");
        cmd.args(["-i", "-s", "-w", &std::process::id().to_string()]);
        cmd
    } else if cfg!(target_os = "linux") {
        let mut cmd = command("systemd-inhibit");
        // `cat` ends when the pipe from Obsidia is closed
        cmd.args([
            "--what=idle:sleep",
            "--who=Obsidia",
            "--why=Working with a connected device",
            "--mode=block",
            "cat",
        ])
        .stdin(Stdio::piped());
        cmd
    } else {
        return None;
    };
    cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok()
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        #[cfg(windows)]
        // SAFETY: see `new`.
        unsafe {
            use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS};
            SetThreadExecutionState(ES_CONTINUOUS);
        }
        if let Some(mut child) = self.helper.take() {
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
