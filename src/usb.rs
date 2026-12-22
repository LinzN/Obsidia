//! Apple devices as the operating system sees them on USB - including those
//! Obsidia cannot use yet because a driver, a service or a permission is
//! missing. This tells "nothing is plugged in" from "something is wrong".

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    pub product_id: u16,
    /// Only known in recovery and DFU mode, where it is part of the USB
    /// serial number.
    pub ecid: Option<String>,
    /// Windows: the driver works. Linux: this user may open the device.
    pub usable: bool,
}

impl UsbDevice {
    /// Recovery, DFU and the other modes `irecovery` talks to.
    pub fn is_recovery(&self) -> bool {
        matches!(
            self.product_id,
            0x1222 | 0x1227 | 0x1280..=0x1283 | 0x1338 | 0x1881 | 0xf014
        )
    }

    /// iPhone, iPad or iPod that is started normally.
    pub fn is_normal(&self) -> bool {
        matches!(self.product_id, 0x1290..=0x12af)
    }
}

/// Connected Apple devices. `None` if the system does not tell.
pub fn apple_devices() -> Option<Vec<UsbDevice>> {
    system::apple_devices()
}

/// `0x001C4D2E0A88002E` from `SDOM:01 CPID:8020 ... ECID:001C4D2E0A88002E ...`.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
fn parse_ecid(serial: &str) -> Option<String> {
    let serial = serial.to_ascii_uppercase();
    let digits: String = serial
        .split_once("ECID:")?
        .1
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect();
    (!digits.is_empty()).then(|| format!("0x{digits}"))
}

#[cfg(target_os = "linux")]
mod system {
    use super::UsbDevice;
    use std::ffi::CString;
    use std::path::Path;

    pub fn apple_devices() -> Option<Vec<UsbDevice>> {
        // tests/cli.rs brings its own device
        let test = std::env::var_os("OBSIDIA_TEST_USB").filter(|_| cfg!(debug_assertions));
        read(
            test.as_deref()
                .unwrap_or("/sys/bus/usb/devices".as_ref())
                .as_ref(),
        )
    }

    pub(super) fn read(root: &Path) -> Option<Vec<UsbDevice>> {
        let entries = std::fs::read_dir(root).ok()?;
        let mut devices = Vec::new();
        for dir in entries.flatten().map(|e| e.path()) {
            let text = |name: &str| {
                std::fs::read_to_string(dir.join(name))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            };
            if text("idVendor") != "05ac" {
                continue;
            }
            let Ok(product_id) = u16::from_str_radix(&text("idProduct"), 16) else {
                continue;
            };
            let number = |name: &str| text(name).parse::<u32>().unwrap_or(0);
            let node = format!(
                "/dev/bus/usb/{:03}/{:03}",
                number("busnum"),
                number("devnum")
            );
            devices.push(UsbDevice {
                product_id,
                ecid: super::parse_ecid(&text("serial")),
                usable: may_open(&node),
            });
        }
        Some(devices)
    }

    fn may_open(node: &str) -> bool {
        CString::new(node).is_ok_and(|node| {
            // SAFETY: `node` is a valid, terminated string. Only asks for the
            // permission, opening the device would wake it up.
            unsafe { libc::access(node.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
        })
    }
}

#[cfg(windows)]
mod system {
    use super::UsbDevice;
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_DevNode_Status, CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW,
        CM_Locate_DevNodeW, CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT,
        CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS,
    };

    pub fn apple_devices() -> Option<Vec<UsbDevice>> {
        let ids = present_usb_devices()?;
        // a device and its functions (`&MI_01`) are listed separately
        let (functions, whole): (Vec<_>, Vec<_>) = ids
            .iter()
            .filter_map(|id| Some((super::parse_instance_id(id)?, driver_works(id))))
            .partition(|(id, _)| id.function);
        let devices = whole.into_iter().map(|(id, works)| UsbDevice {
            product_id: id.product_id,
            usable: works
                && functions
                    .iter()
                    .all(|(f, works)| f.product_id != id.product_id || *works),
            ecid: id.ecid,
        });
        Some(devices.collect())
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn present_usb_devices() -> Option<Vec<String>> {
        let filter = wide("USB");
        let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
        let mut len = 0u32;
        // SAFETY: valid, terminated filter and an out parameter for the size.
        if unsafe { CM_Get_Device_ID_List_SizeW(&mut len, filter.as_ptr(), flags) } != CR_SUCCESS {
            return None;
        }
        let mut buf = vec![0u16; len as usize + 512];
        // SAFETY: the buffer is at least as long as stated.
        let rc = unsafe {
            CM_Get_Device_ID_ListW(filter.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, flags)
        };
        if rc != CR_SUCCESS {
            return None;
        }
        Some(
            buf.split(|c| *c == 0)
                .filter(|id| !id.is_empty())
                .map(String::from_utf16_lossy)
                .collect(),
        )
    }

    /// False if Windows reports a problem, e.g. "no driver installed".
    fn driver_works(id: &str) -> bool {
        let id = wide(id);
        let (mut node, mut status, mut problem) = (0u32, 0, 0);
        // SAFETY: valid, terminated string and out parameters of the right type.
        unsafe {
            if CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) != CR_SUCCESS {
                return true; // unplugged in the meantime
            }
            CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) != CR_SUCCESS || problem == 0
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod system {
    pub fn apple_devices() -> Option<Vec<super::UsbDevice>> {
        None
    }
}

/// How Windows names a device: `USB\VID_05AC&PID_12A8\00008110001A2B3C`.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, PartialEq)]
struct InstanceId {
    product_id: u16,
    /// One function of a device (`&MI_01`), not the whole one.
    function: bool,
    ecid: Option<String>,
}

#[cfg_attr(not(windows), allow(dead_code))]
fn parse_instance_id(id: &str) -> Option<InstanceId> {
    let id = id.to_ascii_uppercase();
    let rest = id.strip_prefix("USB\\VID_05AC&PID_")?;
    Some(InstanceId {
        product_id: u16::from_str_radix(rest.get(..4)?, 16).ok()?,
        function: rest[4..].starts_with("&MI_"),
        ecid: parse_ecid(rest),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_windows_instance_ids() {
        let id = |product_id, function, ecid: Option<&str>| {
            Some(InstanceId {
                product_id,
                function,
                ecid: ecid.map(String::from),
            })
        };
        assert_eq!(
            parse_instance_id(r"USB\VID_05AC&PID_12A8\00008110001A2B3C4D5E801E"),
            id(0x12a8, false, None)
        );
        assert_eq!(
            parse_instance_id(
                r"USB\VID_05AC&PID_1281\SDOM:01_CPID:8020_CPRV:11_ECID:001C4D2E0A88002E_IBFL:3D"
            ),
            id(0x1281, false, Some("0x001C4D2E0A88002E"))
        );
        assert_eq!(
            parse_instance_id(r"usb\vid_05ac&pid_12a8&mi_01\6&1a2b3c&0&0001"),
            id(0x12a8, true, None)
        );
        assert_eq!(parse_instance_id(r"USB\VID_046D&PID_C52B\5&1"), None);
        assert_eq!(parse_instance_id(r"USB\ROOT_HUB30\4&1"), None);
        assert_eq!(parse_instance_id(r"USB\VID_05AC&PID_12"), None);
    }

    #[test]
    fn knows_the_modes() {
        let device = |product_id| UsbDevice {
            product_id,
            ecid: None,
            usable: true,
        };
        for id in [0x1227, 0x1280, 0x1281, 0x1283] {
            assert!(
                device(id).is_recovery() && !device(id).is_normal(),
                "{id:x}"
            );
        }
        for id in [0x1290, 0x12a8, 0x12ab] {
            assert!(
                device(id).is_normal() && !device(id).is_recovery(),
                "{id:x}"
            );
        }
        // an Apple keyboard
        assert!(!device(0x024f).is_normal() && !device(0x024f).is_recovery());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn reads_the_linux_device_tree() {
        let root = std::env::temp_dir().join(format!("obsidia-usb-{}", std::process::id()));
        for (name, files) in [
            (
                "1-1",
                vec![
                    ("idVendor", "05ac"),
                    ("idProduct", "1281"),
                    (
                        "serial",
                        "CPID:8120 BDID:0C ECID:001319160286001E IBFL:3C SRNM:[F2LXK1ABCD]",
                    ),
                ],
            ),
            ("1-2", vec![("idVendor", "046d"), ("idProduct", "c52b")]),
            ("1-1:1.0", vec![]),
        ] {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            for (file, text) in files {
                std::fs::write(dir.join(file), format!("{text}\n")).unwrap();
            }
        }
        let found = system::read(&root).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].product_id, 0x1281);
        assert_eq!(found[0].ecid.as_deref(), Some("0x001319160286001E"));
        assert!(!found[0].usable);
        assert_eq!(system::read(&root.join("missing")), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
