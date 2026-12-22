<p align="center">
  <img src="assets/logo-512.png" width="128" alt="Obsidia logo">
</p>

<h1 align="center">Obsidia</h1>

<p align="center">
  A <a href="https://mirranet.de">MirraNET</a> project ·
  <a href="https://github.com/LinzN/obsidia">GitHub</a> ·
  <a href="https://github.com/LinzN/obsidia/releases">Releases</a>
</p>

A firmware flashing tool for **iPhone and iPad**, written in Rust.
Runs on **Windows**, **Linux** and **macOS** - with a modern graphical interface and a full CLI.

![Obsidia](docs/screenshot.png)

Obsidia talks to Apple devices through the open-source
[libimobiledevice](https://libimobiledevice.org) stack and fetches firmware metadata
from [ipsw.me](https://ipsw.me).

## Features

- Clear layout: Device, Flash and Toolbox tabs, firmware list in the middle,
  device and flash options on the right
- Detect iPhones / iPads in **Normal**, **Recovery** and **DFU** mode, with model, OS version,
  capacity, battery, serial, ECID and UDID
- Browse firmwares for the connected device or **any** iPhone / iPad model
- See at a glance which versions Apple **currently signs**
- **Download** IPSW files with progress, resume and SHA-1 verification; the downloads window
  shows speed and remaining time
- **Flash** with one click: update (keep data) or clean restore (erase)
- Checks before anything on the device changes: drivers, free space, the right model, an
  undamaged file and whether Apple still signs the version
- Starts over by itself after a lost connection. If a restore fails, Obsidia says why and
  what state the device is in
- Drag & drop a local `.ipsw` onto the window to flash it
- Downloaded firmware is reused while Apple signs it; optional auto-clean removes expired files
- Step-by-step guides for recovery and DFU mode for every iPhone and iPad generation
- Apple drivers (Windows): notices a missing Apple Mobile Device Service and installs the classic USB drivers from Apple's iTunes installer
  (signature checked, without iTunes itself). They fix aborted uploads in recovery mode that
  are common with the Microsoft Store drivers on iPhone 14 and newer
- Battery & diagnostics: battery health (maximum capacity, charge cycles, temperature),
  IMEI, model number, activation state, storage; export as a text report, restart or shut
  down the device
- DFU assistant: a timer walks you through the button sequence and detects DFU mode live
- Backups: back up, restore (also onto another device), delete, turn backup encryption on or off
- Flash several connected devices of the same model one after another
- Apps: list installed apps with size, uninstall, install `.ipa` files
- Photos & media: copy the camera roll, take screenshots (up to iOS 16), copy crash reports
- Console: live system log of the device with filter, pause and export
- Warning before erasing a device with "Find My" turned on (Activation Lock)
- Optional automatic download of the newest firmware for connected devices
- English and German user interface (follows the system language, can be changed in the settings)
- Enter / exit recovery mode
- Live log with progress of every operation

> Apple only allows installing firmwares that are **currently signed**.
> Downgrades to unsigned versions are not possible (unsigned versions can still be downloaded).

## Installation

Installers for every platform are attached to each
[release](https://github.com/LinzN/obsidia/releases).

### Windows

1. Install Apple's USB drivers: the **Apple Devices** app (Microsoft Store) or iTunes.
   Obsidia notices when they are missing and can install them (*Toolbox > Apple Drivers*).
2. Run `obsidia-<version>-x64.msi`.

The installer ships the libimobiledevice tools, so nothing else is needed. Obsidia shows
up in the start menu and can be removed via *Apps & features*.

> **Smart App Control:** the MSI and the bundled tools are not code-signed.
> If Windows' Smart App Control is turned on, it blocks them
> (`os error 4551`). Turn it off under *Windows Security > App & browser control*.

### Microsoft Store

Obsidia is available in the [Microsoft Store](https://apps.microsoft.com/detail/9nsg9p945vbz).
The Store version is signed by Microsoft, so Smart App Control and SmartScreen don't block it,
and it is updated through the Store (the built-in update check is turned off there).
It cannot install Apple's drivers itself: if they are missing, Obsidia downloads Apple's
driver package and opens the folder so you can run it. The MSIX package is attached to every
release (`obsidia-<version>-x64-store.msix`) for upload to Partner Center.

### Linux (Debian / Ubuntu)

Install from the MirraNET APT repository, so `apt` keeps Obsidia up to date:

```sh
sudo install -d /etc/apt/keyrings
sudo curl -fsSL https://apt.mirranet.de/mirranet.gpg -o /etc/apt/keyrings/mirranet.gpg
echo "deb [signed-by=/etc/apt/keyrings/mirranet.gpg] https://apt.mirranet.de stable main" \
    | sudo tee /etc/apt/sources.list.d/mirranet.list
sudo apt update && sudo apt install obsidia
```

Or install a downloaded package directly:

```sh
sudo apt install ./obsidia_<version>-1_amd64.deb
```

The package contains the libimobiledevice tools, because Ubuntu 24.04 and Debian 12 install
versions that can't restore iOS 16 and newer. Obsidia appears in the application menu.

### macOS

Open `obsidia-<version>-macos-arm64.dmg` and drag Obsidia into *Applications*. It needs a Mac
with Apple silicon, the libimobiledevice tools are part of the app.

The app is not notarized yet, so macOS blocks the first launch. Open it once, then click
*Open Anyway* under *System Settings > Privacy & Security*.

## Files

| Folder | Content |
|---|---|
| `C:\Obsidia\Firmware` (Windows), `Documents/Obsidia/Firmware` (Linux, macOS) | Downloaded IPSW files (reused while signed) |
| `Documents/Obsidia/Backups` | Device backups |
| `Documents/Obsidia/Logs` | Log of every restore, Obsidia's own log (`obsidia.log`), saved device logs |
| `Documents/Obsidia/Reports` | Exported device reports |
| `Documents/Obsidia/Photos`, `Screenshots`, `CrashReports` | Copied from the device |

On Windows the firmware folder is shared by all users of the computer, so a firmware file
is downloaded only once. The installer creates it with write access for all users; it is
kept when Obsidia is uninstalled. Firmware from the per-user folder of earlier versions is
moved there on start-up. The folder can be changed in the settings.

## Updates

Obsidia checks GitHub for a new release on start-up. If one is available, an info bar
offers to download and install it (the installer is verified against the release's
`SHA256SUMS`). You can also check manually under *Toolbox > Updates* or with
`obsidia update`.

The check can be turned off in the settings. In managed environments administrators can
disable it for everyone, e.g. via Group Policy / registry:

```
HKEY_LOCAL_MACHINE\Software\Policies\MirraNET\Obsidia
    DisableUpdates (DWORD) = 1
```

or with the environment variable `OBSIDIA_NO_UPDATE_CHECK=1`. Users without administrator
rights are told about new versions but are not offered the installer.
`OBSIDIA_UPDATE_URL` points the updater to a different release endpoint.

## Tool lookup

Obsidia looks for the libimobiledevice tools in this order:

1. the directory in `OBSIDIA_TOOLS`
2. a `tools` folder next to the executable; Linux: `/usr/lib/obsidia/tools`
3. the directory of the executable
4. `PATH`
5. Windows: `C:\msys64\ucrt64\bin`, `C:\msys64\mingw64\bin`, `C:\msys64\clang64\bin`;
   macOS: `/opt/homebrew/bin`, `/usr/local/bin`; Linux: `/usr/bin`, `/usr/local/bin`

Relative entries in `PATH` are ignored. An `idevicerestore` from before iOS 16 is not used for
newer versions, because the restore would fail half-way.

## Command line

Without arguments Obsidia opens the GUI. All functions are also available on the CLI:

```sh
obsidia list                          # show connected devices
obsidia firmwares                     # signed firmwares for the connected device
obsidia firmwares -p iPad13,18 --all  # any model, incl. unsigned
obsidia download -v 18.1              # download into the cache
obsidia backup                        # backup into Documents/Obsidia/Backups
obsidia flash                         # erase-restore to the latest signed firmware
obsidia flash -v 18.1 --update        # update to a specific version, keep data
obsidia flash -f ~/Downloads/x.ipsw   # local IPSW
obsidia recovery | exit-recovery
obsidia update                           # check for and install a new version
```

With several devices connected, select one with `-u <UDID|ECID|serial number>`.
`flash` asks before it starts, `-y` skips the question. Ctrl+C stops a download, a backup or
a restore cleanly. The exit code is 0 only if everything worked.

Set `OBSIDIA_API` to use an ipsw.me-compatible mirror.

## Build from source

```sh
cargo build --release
cargo test
```

`tests/cli.rs` flashes imitated devices, so no iPhone is needed.

On Linux the GUI needs the usual X11/Wayland development headers:
`libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev libxrandr-dev libxi-dev libgl1-mesa-dev`.

`packaging/build-tools.sh dist/tools` builds the libimobiledevice tools on Linux and macOS, in the
versions set in `packaging/tools.txt`. The Windows package uses the same versions. Point
`OBSIDIA_TOOLS` to the folder to use them without a package.

Packaging lives in `packaging/` (WiX MSI, `cargo deb`, `.app`/`.dmg`). GitHub Actions
runs the tests and builds all installers on every push (`build.yml`). Releases: run
*Actions > Release > Run workflow* and enter the version (e.g. `1.2.0`; empty = next patch
version). The workflow sets the version, commits and tags it and starts the build, which
publishes the GitHub release if all tests pass.
Locally the same works with `scripts/release.sh 1.2.0` and `git push origin main v1.2.0`.

## Troubleshooting

- **Device not found (Windows):** Obsidia shows a notice when the Apple Mobile Device
  Service is missing or stopped. Install the Apple drivers from there, or the Apple Devices
  app / iTunes, and make sure the device shows up there.
- **Uploads abort in recovery mode (iPhone 14 and newer):** install the classic Apple
  drivers (*Toolbox > Apple Drivers*) instead of the Store app's drivers.
- **Something failed:** `Documents/Obsidia/Logs` contains the log of every restore and of
  Obsidia itself.
- **Backup restore fails:** turn off "Find My" on the device first.
- **Restore fails:** put the device into **DFU mode** and try again.
- **Activation Lock** still applies after a restore - you need the Apple ID password.

## Privacy

See [docs/PRIVACY.md](docs/PRIVACY.md).

## Security

A security assessment for companies evaluating Obsidia is available in
[docs/SECURITY_ASSESSMENT.md](docs/SECURITY_ASSESSMENT.md).

## About

Obsidia is developed by [MirraNET](https://mirranet.de). Source code, issues and releases:
[github.com/LinzN/obsidia](https://github.com/LinzN/obsidia).

## License

MIT. The packages also contain the tools of [libimobiledevice](https://github.com/libimobiledevice)
(LGPL-2.1, LGPL-3.0 and GPL-2.0) and libraries they need. Their exact versions and license texts
are in the `tools` folder of the package, on Linux in `/usr/share/doc/obsidia/tools`.
Icons: [Phosphor Icons](https://phosphoricons.com) (MIT). Font: [Inter](https://rsms.me/inter/)
(SIL Open Font License, see `assets/fonts/Inter-LICENSE.txt`).
