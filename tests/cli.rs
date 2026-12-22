//! Runs the whole program with imitated tools (`fake-tool.sh`), to see what it
//! does when a cable comes loose, Apple refuses a version, the file is wrong
//! or somebody loses patience.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOOLS: [&str; 6] = [
    "idevice_id",
    "ideviceinfo",
    "ideviceenterrecovery",
    "irecovery",
    "idevicerestore",
    "idevicebackup2",
];
const UDID: &str = "00008120-0000000000001234";

/// A computer with one iPhone that runs version 18.2.
struct Bench {
    dir: PathBuf,
    api: String,
}

impl Bench {
    /// `restores` says how the next attempts to flash the device end.
    fn new(name: &str, restores: &[&str]) -> Self {
        let dir = std::env::temp_dir().join(format!("obsidia-cli-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for folder in ["home", "tools", "fake"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-tool.sh");
        for tool in TOOLS {
            std::os::unix::fs::symlink(&script, dir.join("tools").join(tool)).unwrap();
        }
        let bench = Bench {
            api: serve(ipsw("18.3", "22D63", "iPhone15,2")),
            dir,
        };
        bench.set("mode", "normal");
        bench.set("restores", &restores.join("\n"));
        bench.set("find-my", "false");
        bench.set(
            "info",
            "DeviceName: Anna\nProductType: iPhone15,2\nProductVersion: 18.2\n\
             BuildVersion: 22C152\nSerialNumber: F2LXK1ABCD\nUniqueChipID: 4660",
        );
        bench.set(
            "recovery-info",
            "CPID: 0x8120\nECID: 0x0000000000001234\nSRNM: F2LXK1ABCD\nMODE: Recovery\n\
             PRODUCT: iPhone15,2\nMODEL: d73ap\nNAME: iPhone 14 Pro",
        );
        bench
    }

    fn path(&self, file: &str) -> PathBuf {
        self.dir.join("fake").join(file)
    }

    fn set(&self, file: &str, text: &str) {
        fs::write(self.path(file), format!("{text}\n")).unwrap();
    }

    fn file(&self, name: &str, data: &[u8]) -> String {
        let path = self.dir.join(name);
        fs::write(&path, data).unwrap();
        path.display().to_string()
    }

    /// Another program in the place of a tool.
    fn replace_tool(&self, name: &str, script: &str) {
        let path = self.dir.join("tools").join(name);
        fs::remove_file(&path).unwrap();
        fs::write(&path, script).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&path, mode).unwrap();
    }

    fn start(&self, args: &[&str]) -> Child {
        let output = fs::File::create(self.dir.join("output")).unwrap();
        Command::new(env!("CARGO_BIN_EXE_obsidia"))
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.dir.join("home"))
            .env("FAKE", self.dir.join("fake"))
            .env("OBSIDIA_TOOLS", self.dir.join("tools"))
            .env("OBSIDIA_API", &self.api)
            // only the imitated device counts, not what is plugged in here
            .env("OBSIDIA_TEST_USB", "/nonexistent")
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap()
    }

    fn output(&self) -> String {
        fs::read_to_string(self.dir.join("output")).unwrap()
    }

    /// Whether it says that it has worked, and everything it prints.
    fn run(&self, args: &[&str]) -> (bool, String) {
        let status = self.start(args).wait().unwrap();
        (status.success(), self.output())
    }

    /// How the restore tool was called.
    fn restores(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.path("calls")).unwrap_or_default();
        calls
            .lines()
            .filter(|l| l.starts_with("idevicerestore") && !l.ends_with("--version"))
            .map(String::from)
            .collect()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.set("enough", "");
        if std::thread::panicking() {
            println!("{}:\n{}", self.dir.display(), self.output());
        } else {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The firmware list of ipsw.me and one file.
fn serve(file: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let list = serde_json::json!({
        "name": "iPhone 14 Pro",
        "firmwares": [
            {
                "identifier": "iPhone15,2", "version": "18.3", "buildid": "22D63",
                "url": format!("{address}/iPhone15,2_18.3_22D63_Restore.ipsw"),
                "filesize": file.len(), "signed": true,
            },
            {
                "identifier": "iPhone15,2", "version": "18.1", "buildid": "22B83",
                "url": format!("{address}/iPhone15,2_18.1_22B83_Restore.ipsw"),
                "filesize": 1000, "signed": false,
            },
        ],
    })
    .to_string();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = String::new();
            let mut lines = BufReader::new(stream.try_clone().unwrap());
            let _ = lines.read_line(&mut request);
            let mut line = String::new();
            while lines.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let body = if request.contains("/device/") {
                list.as_bytes()
            } else {
                &file
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
        }
    });
    address
}

/// The smallest file that passes as firmware: a zip archive with nothing but
/// its description.
fn ipsw(version: &str, build: &str, product: &str) -> Vec<u8> {
    let name = b"Restore.plist";
    let plist = format!(
        "<plist version=\"1.0\"><dict><key>ProductVersion</key><string>{version}</string>\
         <key>ProductBuildVersion</key><string>{build}</string><key>SupportedProductTypes</key>\
         <array><string>{product}</string></array></dict></plist>"
    );
    let size = (plist.len() as u32).to_le_bytes();
    let mut file = b"PK\x03\x04\x14\0\0\0\0\0\0\0\0\0\0\0\0\0".to_vec();
    file.extend([size, size].concat());
    file.extend([name.len() as u8, 0, 0, 0]);
    file.extend(name);
    file.extend(plist.as_bytes());
    let directory = file.len() as u32;
    file.extend(b"PK\x01\x02\x14\0\x14\0\0\0\0\0\0\0\0\0\0\0\0\0");
    file.extend([size, size].concat());
    file.extend([name.len() as u8, 0]);
    file.extend([0; 16]);
    file.extend(name);
    let length = file.len() as u32 - directory;
    file.extend(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
    file.extend(length.to_le_bytes());
    file.extend(directory.to_le_bytes());
    file.extend([0, 0]);
    file
}

#[test]
fn downloads_and_flashes_the_newest_version() {
    let bench = Bench::new("flash", &["finished"]);
    let (ok, output) = bench.run(&["flash", "--yes"]);
    assert!(ok && output.contains("completed successfully"), "{output}");
    let calls = bench.restores();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].starts_with("idevicerestore -e -i 0x1234 /"));
    assert!(calls[0].ends_with("iPhone15,2_18.3_22D63_Restore.ipsw"));
}

#[test]
fn keeping_the_data_is_not_erasing() {
    let bench = Bench::new("update", &["finished"]);
    let (ok, output) = bench.run(&["flash", "--yes", "--update"]);
    assert!(ok, "{output}");
    assert!(bench.restores()[0].starts_with("idevicerestore -i 0x1234 /"));
}

#[test]
fn starts_again_after_a_lost_connection() {
    let bench = Bench::new("unplugged", &["unplugged", "finished"]);
    let (ok, output) = bench.run(&["flash", "--yes"]);
    assert!(ok, "{output}");
    assert!(output.contains("connection to the device was lost"));
    assert_eq!(bench.restores().len(), 2);
}

#[test]
fn a_restore_without_confirmation_has_failed() {
    let bench = Bench::new("interrupted", &["interrupted", "finished"]);
    let config = bench.dir.join("home").join(if cfg!(target_os = "macos") {
        "Library/Application Support/obsidia"
    } else {
        ".config/obsidia"
    });
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("settings.json"), "{\"auto_retry\": false}").unwrap();
    let (ok, output) = bench.run(&["flash", "--yes"]);
    assert!(!ok && !output.contains("successfully"), "{output}");
    assert!(output.contains("has to be flashed again"), "{output}");
    assert_eq!(bench.restores().len(), 1);
}

#[test]
fn a_refusal_by_apple_is_final_and_harmless() {
    let bench = Bench::new("refused", &["refused", "finished"]);
    let (ok, output) = bench.run(&["flash", "--yes"]);
    assert!(!ok && output.contains("Apple does not sign"), "{output}");
    assert!(output.contains("Nothing was deleted"), "{output}");
    assert_eq!(bench.restores().len(), 1);
}

#[test]
fn unusable_files_never_reach_the_device() {
    let good = ipsw("18.3", "22D63", "iPhone15,2");
    for (name, data, update, reason) in [
        ("cut", good[..good.len() / 2].to_vec(), false, "damaged"),
        ("web-page", b"<html>".to_vec(), false, "damaged"),
        (
            "other-model",
            ipsw("18.3", "22D63", "iPad13,18"),
            false,
            "not made for",
        ),
        (
            "unsigned",
            ipsw("18.1", "22B83", "iPhone15,2"),
            false,
            "no longer signs",
        ),
        (
            "older",
            ipsw("17.7", "21H16", "iPhone15,2"),
            true,
            "only possible with \"Erase\"",
        ),
    ] {
        let bench = Bench::new(name, &["finished"]);
        let file = bench.file("a.ipsw", &data);
        let mut args = vec!["flash", "--yes", "--ipsw", &file];
        if update {
            args.push("--update");
        }
        let (ok, output) = bench.run(&args);
        assert!(!ok && output.contains(reason), "{name}: {output}");
        assert_eq!(bench.restores(), [""; 0], "{name}");
    }
}

#[test]
fn needs_an_answer_before_it_erases() {
    let bench = Bench::new("question", &["finished"]);
    bench.set("find-my", "true");
    let (_, output) = bench.run(&["flash"]);
    assert!(output.contains("ERASES ALL DATA"), "{output}");
    assert!(output.contains("\"Find My\" is on"), "{output}");
    assert!(output.contains("Aborted"), "{output}");
    assert_eq!(bench.restores(), [""; 0]);
}

#[test]
fn ctrl_c_stops_the_restore_and_says_what_that_means() {
    let bench = Bench::new("ctrl-c", &["endless"]);
    let mut program = bench.start(&["flash", "--yes"]);
    wait_until("restore started", || bench.path("pid").exists());
    // SAFETY: the process has not been waited for yet.
    unsafe { libc::kill(program.id() as libc::pid_t, libc::SIGINT) };
    assert!(!program.wait().unwrap().success());
    assert!(bench.path("stopped").exists());
    let output = bench.output();
    assert!(output.contains("has to be flashed again"), "{output}");
    assert!(!output.contains("successfully"), "{output}");
}

#[test]
fn nobody_disturbs_a_running_restore() {
    let bench = Bench::new("two", &["endless"]);
    let mut program = bench.start(&["flash", "--yes"]);
    wait_until("restore started", || bench.path("pid").exists());
    let busy = "Another copy of Obsidia";
    assert!(bench.run(&["list"]).1.contains(busy));
    // the restore goes on, although the program that started it is gone
    program.kill().unwrap();
    program.wait().unwrap();
    assert!(bench.run(&["list"]).1.contains(busy));
    bench.set("enough", "");
    wait_until("restore ended", || !bench.run(&["list"]).1.contains(busy));
}

#[test]
fn only_complete_backups_are_a_success() {
    let status = |state: &str| {
        format!(
            "<plist version=\"1.0\"><dict><key>SnapshotState</key>\
             <string>{state}</string></dict></plist>"
        )
    };
    for (name, state, says, good) in [
        ("backup", "finished", "Backup Successful.", true),
        ("backup-stopped", "uploading", "Backup Aborted.", false),
        // the exit code is always the same
        ("backup-silent", "uploading", "", false),
        ("backup-wrong", "uploading", "Backup Successful.", false),
    ] {
        let bench = Bench::new(name, &[]);
        bench.set("backup", &status(state));
        bench.set("backup-output", says);
        let folder = bench.dir.join("backups");
        let (ok, output) = bench.run(&["backup", &folder.display().to_string()]);
        assert_eq!(ok, good, "{name}: {output}");
        assert_eq!(output.contains("incomplete"), !good, "{name}: {output}");
        assert!(folder.join(UDID).is_dir());
    }
}

#[test]
fn tells_what_is_wrong_with_the_device() {
    let bench = Bench::new("device", &[]);
    let (ok, output) = bench.run(&["list"]);
    assert!(ok && output.contains("Anna") && output.contains("18.2 (22C152)"));

    bench.set("locked", "");
    assert!(bench.run(&["list"]).1.contains("Trust this computer"));

    bench.set("mode", "recovery");
    let (_, output) = bench.run(&["list"]);
    assert!(output.contains("[Recovery] iPhone iPhone15,2"), "{output}");
    let (ok, output) = bench.run(&["exit-recovery"]);
    assert!(ok, "{output}");

    bench.set("mode", "gone");
    let (ok, output) = bench.run(&["flash", "--yes"]);
    assert!(!ok && output.contains("no device found"), "{output}");
    // it is there, but not the one that was asked for
    bench.set("mode", "recovery");
    let (ok, output) = bench.run(&["flash", "--yes", "--udid", "0x9999"]);
    assert!(!ok && output.contains("not found"), "{output}");
    assert_eq!(bench.restores(), [""; 0]);
}

#[test]
fn a_broken_installation_is_noticed_before_the_download() {
    let bench = Bench::new("broken", &["finished"]);
    bench.replace_tool(
        "idevicerestore",
        "#!/bin/sh\necho 'idevicerestore: error while loading shared libraries: \
         libimobiledevice.so.6: cannot open shared object file' >&2\nexit 127\n",
    );
    let (ok, output) = bench.run(&["flash", "--yes"]);
    assert!(!ok && output.contains("libimobiledevice.so.6"), "{output}");
    assert!(!output.contains("Downloading"), "{output}");
}

#[test]
fn a_restore_tool_from_before_ios_16_is_not_used_for_it() {
    let bench = Bench::new("old", &["finished"]);
    // names a part of the firmware, but not those that came with iOS 16
    let script = "#!/bin/sh\necho idevicerestore 1.0.0 RestoreSEP\n";
    bench.replace_tool("idevicerestore", script);
    let (ok, output) = bench.run(&["flash", "--yes"]);
    assert!(
        !ok && output.contains("too old for version 18.3"),
        "{output}"
    );
    assert!(!output.contains("Downloading"), "{output}");
    let file = bench.file("local.ipsw", &ipsw("18.3", "22D63", "iPhone15,2"));
    let (ok, output) = bench.run(&["flash", "--yes", "--ipsw", &file]);
    assert!(
        !ok && output.contains("too old for version 18.3"),
        "{output}"
    );
}
