//! The connected devices as the window shows them, and which one the user
//! works with. The point of all this: Obsidia must never act on a different
//! device than the one that was chosen.

use crate::device::{self, Device, Mode};
use std::collections::HashMap;

/// A device is taken off the list when this many scans in a row did not find
/// it. A single one can miss it.
const MISSES: u8 = 2;
/// After this many failed scans in a row nothing is known any more.
const FAILURES: u8 = 3;

/// Result of a scan; an error means that nothing can be said.
pub(super) type Found = Result<Vec<Device>, String>;

struct Seen {
    device: Device,
    /// Scans in a row that did not find it.
    missed: u8,
    /// When it was connected and when it was last seen, see [`Devices::now`].
    since: u64,
    last: u64,
}

/// Devices found in one way: in normal mode or in recovery / DFU mode.
#[derive(Default)]
struct Probe {
    seen: Vec<Seen>,
    failures: u8,
    /// Why the last scan failed.
    error: Option<String>,
}

impl Probe {
    fn update(&mut self, found: Found, now: u64) {
        let devices = match found {
            Ok(devices) => devices,
            Err(e) => {
                self.error = Some(e);
                self.failures = self.failures.saturating_add(1);
                if self.failures >= FAILURES {
                    self.seen.clear();
                }
                return;
            }
        };
        self.error = None;
        self.failures = 0;
        for seen in &mut self.seen {
            seen.missed += 1;
        }
        for device in devices {
            match self.seen.iter_mut().find(|s| s.device.is(&device)) {
                Some(seen) => {
                    seen.device = device;
                    seen.missed = 0;
                    seen.last = now;
                }
                None => self.seen.push(Seen {
                    device,
                    missed: 0,
                    since: now,
                    last: now,
                }),
            }
        }
        self.seen.retain(|s| s.missed < MISSES);
    }
}

/// What a scan has changed, for the log.
#[derive(Debug, PartialEq)]
pub(super) enum Change {
    Connected(Device),
    Restarted(Device),
    Disconnected(Device),
}

#[derive(Default)]
pub(super) struct Devices {
    normal: Probe,
    recovery: Probe,
    list: Vec<Device>,
    /// The device the user works with, as it was last seen, and when that
    /// was. It stays selected while it is gone, e.g. because it restarts into
    /// recovery mode.
    selected: Option<(Device, u64)>,
    /// Version each device had when it was last started normally, by ECID.
    versions: HashMap<u64, String>,
    /// Counts the scans, which puts everything in order.
    now: u64,
}

impl Devices {
    pub fn list(&self) -> &[Device] {
        &self.list
    }

    /// The selected device, if it is connected.
    pub fn current(&self) -> Option<&Device> {
        self.find(&self.selected.as_ref()?.0)
    }

    /// The selected device, if it is not connected.
    pub fn missing(&self) -> Option<&Device> {
        let (device, _) = self.selected.as_ref()?;
        self.find(device).is_none().then_some(device)
    }

    pub fn is_current(&self, device: &Device) -> bool {
        self.selected.as_ref().is_some_and(|(d, _)| d.is(device))
    }

    /// This device as it is now, if it is connected.
    pub fn find(&self, device: &Device) -> Option<&Device> {
        self.list.iter().find(|d| d.is(device))
    }

    pub fn select(&mut self, device: &Device) {
        self.selected = Some((device.clone(), self.now));
    }

    /// The version that is installed on this device. In recovery mode it does
    /// not tell, but it may have done so before.
    pub fn version_of<'a>(&'a self, device: &'a Device) -> Option<&'a str> {
        let known = || self.versions.get(&device::parse_ecid(&device.ecid)?);
        device.version.as_ref().or_else(known).map(String::as_str)
    }

    /// Why devices can't be found at the moment.
    pub fn error(&self) -> Option<&str> {
        let recovery = self.recovery.error.as_deref();
        self.normal.error.as_deref().or(recovery)
    }

    pub fn found_normal(&mut self, found: Found) -> Vec<Change> {
        self.now += 1;
        self.normal.update(found, self.now);
        self.update()
    }

    pub fn found_recovery(&mut self, found: Found) -> Vec<Change> {
        self.now += 1;
        self.recovery.update(found, self.now);
        self.update()
    }

    fn update(&mut self) -> Vec<Change> {
        let mut all: Vec<&Seen> = Vec::new();
        for seen in self.normal.seen.iter().chain(&self.recovery.seen) {
            // while a device changes its mode, both ways can find it
            match all.iter_mut().find(|s| s.device.is(&seen.device)) {
                Some(other) if other.last < seen.last => *other = seen,
                Some(_) => {}
                None => all.push(seen),
            }
        }

        for seen in &all {
            let ecid = device::parse_ecid(&seen.device.ecid);
            if let (Some(ecid), Some(version)) = (ecid, &seen.device.version) {
                self.versions.insert(ecid, version.clone());
            }
        }

        let mut changes = Vec::new();
        for seen in &all {
            match self.list.iter().find(|d| d.is(&seen.device)) {
                None => changes.push(Change::Connected(seen.device.clone())),
                Some(d) if d.mode != seen.device.mode => {
                    changes.push(Change::Restarted(seen.device.clone()));
                }
                Some(_) => {}
            }
        }
        for old in &self.list {
            if !all.iter().any(|s| s.device.is(old)) {
                changes.push(Change::Disconnected(old.clone()));
            }
        }

        self.selected = match self.selected.take() {
            Some((device, last)) => match all.iter().find(|s| s.device.is(&device)) {
                Some(seen) => Some((seen.device.clone(), seen.last)),
                // It may come back. Another device is only selected without
                // asking if it was connected afterwards and is the only one.
                None => match all[..] {
                    [seen] if seen.since > last => Some((seen.device.clone(), seen.last)),
                    _ => Some((device, last)),
                },
            },
            None => all.first().map(|s| (s.device.clone(), s.last)),
        };
        self.list = all.into_iter().map(|s| s.device.clone()).collect();
        changes
    }

    /// Devices in recovery or DFU mode.
    pub fn in_recovery(&self) -> impl Iterator<Item = &Device> {
        self.list.iter().filter(|d| d.mode != Mode::Normal)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn device(ecid: u64, mode: Mode) -> Device {
        let normal = mode == Mode::Normal;
        Device {
            udid: if normal {
                format!("00008120-{ecid:016X}")
            } else {
                String::new()
            },
            // decimal in normal mode, hexadecimal in recovery mode
            ecid: if normal {
                ecid.to_string()
            } else {
                format!("0x{ecid:016x}")
            },
            mode,
            product: "iPhone15,2".into(),
            name: format!("iPhone {ecid}"),
            version: None,
            build: None,
            serial: None,
            battery: None,
            capacity: None,
            trusted: Some(true),
        }
    }

    fn normal(ecids: &[u64]) -> Found {
        Ok(ecids.iter().map(|e| device(*e, Mode::Normal)).collect())
    }

    fn recovery(ecids: &[u64]) -> Found {
        Ok(ecids.iter().map(|e| device(*e, Mode::Recovery)).collect())
    }

    fn is(devices: &Devices, ecid: u64) -> bool {
        devices
            .current()
            .is_some_and(|d| d.is(&device(ecid, Mode::Recovery)))
    }

    #[test]
    fn follows_the_device_into_recovery_mode() {
        let mut devices = Devices::default();
        devices.found_normal(normal(&[1, 2]));
        assert!(is(&devices, 1));
        // number 1 restarts and is gone for a while
        for _ in 0..5 {
            devices.found_normal(normal(&[2]));
            devices.found_recovery(recovery(&[]));
        }
        assert_eq!(devices.list().len(), 1);
        assert!(devices.current().is_none(), "must not jump to number 2");
        assert_eq!(devices.missing().unwrap().name, "iPhone 1");
        devices.found_recovery(recovery(&[1]));
        assert!(is(&devices, 1));
        assert!(devices.missing().is_none());
        assert_eq!(devices.current().unwrap().mode, Mode::Recovery);
    }

    #[test]
    fn one_empty_scan_changes_nothing() {
        let mut devices = Devices::default();
        devices.found_normal(normal(&[1, 2]));
        devices.select(&device(2, Mode::Normal));
        assert_eq!(devices.found_normal(normal(&[])), []);
        assert!(is(&devices, 2));
        assert_eq!(devices.found_normal(normal(&[])).len(), 2);
        assert!(devices.list().is_empty());
        devices.found_normal(normal(&[1, 2]));
        assert!(is(&devices, 2));
    }

    #[test]
    fn only_a_new_device_is_selected_without_asking() {
        let mut devices = Devices::default();
        devices.found_normal(normal(&[1]));
        for _ in 0..3 {
            devices.found_normal(normal(&[]));
        }
        assert!(devices.current().is_none());
        // the next one of a pile
        devices.found_normal(normal(&[2]));
        assert!(is(&devices, 2));
        // two at once: the user has to decide
        for _ in 0..3 {
            devices.found_normal(normal(&[]));
        }
        devices.found_normal(normal(&[3, 4]));
        assert!(devices.current().is_none());
        devices.select(&device(4, Mode::Normal));
        assert!(is(&devices, 4));
    }

    #[test]
    fn the_newer_sighting_counts() {
        let mut devices = Devices::default();
        devices.found_normal(normal(&[1]));
        // still in the old list for a moment
        assert_eq!(
            devices.found_recovery(recovery(&[1])),
            [Change::Restarted(device(1, Mode::Recovery))]
        );
        assert_eq!(devices.list(), [device(1, Mode::Recovery)]);
        assert_eq!(devices.in_recovery().count(), 1);
        // and back
        devices.found_normal(normal(&[1]));
        assert_eq!(devices.list(), [device(1, Mode::Normal)]);
    }

    #[test]
    fn remembers_the_installed_version() {
        let mut devices = Devices::default();
        let mut old = device(1, Mode::Normal);
        old.version = Some("18.3".into());
        devices.found_normal(Ok(vec![old]));
        for _ in 0..2 {
            devices.found_normal(normal(&[]));
        }
        devices.found_recovery(recovery(&[1, 2]));
        assert_eq!(devices.version_of(&device(1, Mode::Recovery)), Some("18.3"));
        assert_eq!(devices.version_of(&device(2, Mode::Recovery)), None);
    }

    #[test]
    fn failed_scans_are_reported_and_tolerated() {
        let mut devices = Devices::default();
        devices.found_normal(normal(&[1]));
        let failed = || Err("usbmuxd does not answer".to_string());
        devices.found_normal(failed());
        assert!(is(&devices, 1));
        assert_eq!(devices.error(), Some("usbmuxd does not answer"));
        devices.found_normal(failed());
        assert_eq!(
            devices.found_normal(failed()),
            [Change::Disconnected(device(1, Mode::Normal))]
        );
        assert_eq!(devices.missing().unwrap().name, "iPhone 1");
        devices.found_normal(normal(&[1]));
        assert!(is(&devices, 1) && devices.error().is_none());
    }
}
