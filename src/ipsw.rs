//! Reads the description inside an IPSW file: which devices it is for and
//! which version it installs. An IPSW is a zip archive, usually larger than
//! 4 GB (zip64). Only the few bytes that are needed are read.

use crate::i18n::tr;
use anyhow::{anyhow, bail, Context, Result};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IpswInfo {
    pub version: String,
    pub build: String,
    /// Product types the firmware can be installed on, e.g. `iPhone15,2`.
    pub products: Vec<String>,
    /// Size of the system image if it is compressed and has to be unpacked to
    /// the disk first, otherwise 0.
    pub unpacked: u64,
}

/// The central directory and the property lists are far smaller than this;
/// the limit keeps a damaged file from using up the memory.
const MAX_PART: u64 = 128 * 1024 * 1024;

/// Reads the description. Fails if the file is incomplete, damaged or not an
/// IPSW at all.
pub fn read(path: &Path) -> Result<IpswInfo> {
    let mut file = File::open(path)
        .with_context(|| format!("{}: {}", tr("The file cannot be opened"), path.display()))?;
    let entries = entries(&mut file)?;
    let unpacked = entries
        .iter()
        .filter(|e| e.name.contains(".dmg"))
        .max_by_key(|e| e.full)
        .filter(|e| e.deflated)
        .map_or(0, |e| e.full);
    // Restore.plist has everything in a few kilobytes, very old files only
    // name their devices in the BuildManifest.
    let mut found = None;
    for name in ["Restore.plist", "BuildManifest.plist"] {
        let Some(entry) = entries.iter().find(|e| e.name == name) else {
            continue;
        };
        let mut info = describe(&extract(&mut file, entry)?)?;
        info.unpacked = unpacked;
        if !info.products.is_empty() && !info.build.is_empty() {
            return Ok(info);
        }
        found = found.or(Some(info));
    }
    found.ok_or_else(|| anyhow!(tr("This is not an iOS or iPadOS firmware file.")))
}

fn describe(plist: &[u8]) -> Result<IpswInfo> {
    let value = plist::Value::from_reader(Cursor::new(plist)).map_err(|_| damaged())?;
    let dict = value.as_dictionary().ok_or_else(damaged)?;
    let text = |key: &str| {
        dict.get(key)
            .and_then(|v| v.as_string())
            .unwrap_or_default()
            .to_string()
    };
    let mut products: Vec<String> = dict
        .get("SupportedProductTypes")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_string())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    if products.is_empty() && !text("ProductType").is_empty() {
        products.push(text("ProductType"));
    }
    Ok(IpswInfo {
        version: text("ProductVersion"),
        build: text("ProductBuildVersion"),
        products,
        unpacked: 0,
    })
}

fn damaged() -> anyhow::Error {
    anyhow!(tr(
        "The firmware file is incomplete or damaged. Delete it and download it again."
    ))
}

struct Entry {
    name: String,
    deflated: bool,
    /// Size in the archive.
    size: u64,
    /// Size once unpacked.
    full: u64,
    /// Position of the entry's own header.
    offset: u64,
}

fn u16_at(buf: &[u8], at: usize) -> Option<u64> {
    let bytes = buf.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes(bytes.try_into().ok()?).into())
}

fn u32_at(buf: &[u8], at: usize) -> Option<u64> {
    let bytes = buf.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?).into())
}

fn u64_at(buf: &[u8], at: usize) -> Option<u64> {
    let bytes = buf.get(at..at.checked_add(8)?)?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

fn read_at(file: &mut File, offset: u64, len: u64) -> Result<Vec<u8>> {
    if len > MAX_PART {
        bail!(damaged());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.take(len).read_to_end(&mut buf)?;
    if buf.len() as u64 != len {
        bail!(damaged());
    }
    Ok(buf)
}

/// Files listed in the archive's directory. The directory is at the very end,
/// so a download or copy that stopped half-way is noticed here.
fn entries(file: &mut File) -> Result<Vec<Entry>> {
    let len = file.seek(SeekFrom::End(0))?;
    // end record (22 bytes) plus a comment of up to 64 KB, plus the locator
    // of the zip64 record in front of it
    let tail_len = len.min(22 + 0xffff + 20);
    let tail_start = len - tail_len;
    let tail = read_at(file, tail_start, tail_len)?;
    let end = tail
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .ok_or_else(damaged)?;
    let (size, offset, comment) = (|| {
        Some((
            u32_at(&tail, end + 12)?,
            u32_at(&tail, end + 16)?,
            u16_at(&tail, end + 20)?,
        ))
    })()
    .ok_or_else(damaged)?;
    if end + 22 + comment as usize > tail.len() {
        bail!(damaged());
    }

    let locator = end
        .checked_sub(20)
        .filter(|at| tail[*at..].starts_with(b"PK\x06\x07"));
    let (size, offset) = match locator {
        Some(at) => {
            let record = read_at(file, u64_at(&tail, at + 8).ok_or_else(damaged)?, 56)?;
            if !record.starts_with(b"PK\x06\x06") {
                bail!(damaged());
            }
            (|| Some((u64_at(&record, 40)?, u64_at(&record, 48)?)))().ok_or_else(damaged)?
        }
        None => (size, offset),
    };
    let directory = read_at(file, offset, size)?;

    let mut entries = Vec::new();
    let mut at = 0;
    while directory.get(at..).is_some_and(|d| !d.is_empty()) {
        let (entry, next) = parse_entry(&directory, at).ok_or_else(damaged)?;
        entries.push(entry);
        at = next;
    }
    Ok(entries)
}

fn parse_entry(dir: &[u8], at: usize) -> Option<(Entry, usize)> {
    if !dir.get(at..)?.starts_with(b"PK\x01\x02") {
        return None;
    }
    let method = u16_at(dir, at + 10)?;
    let mut size = u32_at(dir, at + 20)?;
    let mut full = u32_at(dir, at + 24)?;
    let name_len = u16_at(dir, at + 28)? as usize;
    let extra_len = u16_at(dir, at + 30)? as usize;
    let comment_len = u16_at(dir, at + 32)? as usize;
    let mut offset = u32_at(dir, at + 42)?;
    let name_at = at + 46;
    let extra_at = name_at + name_len;
    let next = extra_at + extra_len + comment_len;
    let name = String::from_utf8_lossy(dir.get(name_at..extra_at)?).into_owned();

    // values that don't fit into 32 bits are in the zip64 field, in this order
    let extra = dir.get(extra_at..extra_at + extra_len)?;
    let mut field = 0;
    while let (Some(id), Some(len)) = (u16_at(extra, field), u16_at(extra, field + 2)) {
        let mut value = field + 4;
        if id == 1 {
            const IN_FIELD: u64 = 0xffff_ffff;
            if full == IN_FIELD {
                full = u64_at(extra, value)?;
                value += 8;
            }
            if size == IN_FIELD {
                size = u64_at(extra, value)?;
                value += 8;
            }
            if offset == IN_FIELD {
                offset = u64_at(extra, value)?;
            }
            break;
        }
        field += 4 + len as usize;
    }
    let entry = Entry {
        name,
        deflated: method == 8,
        size,
        full,
        offset,
    };
    (method == 0 || method == 8 || !entry.name.ends_with(".plist")).then_some((entry, next))
}

fn extract(file: &mut File, entry: &Entry) -> Result<Vec<u8>> {
    let header = read_at(file, entry.offset, 30)?;
    if !header.starts_with(b"PK\x03\x04") {
        bail!(damaged());
    }
    let skip = (|| Some(u16_at(&header, 26)? + u16_at(&header, 28)?))().ok_or_else(damaged)?;
    let start = entry.offset.checked_add(30 + skip).ok_or_else(damaged)?;
    let data = read_at(file, start, entry.size)?;
    if !entry.deflated {
        return Ok(data);
    }
    let mut out = Vec::new();
    flate2::read::DeflateDecoder::new(&data[..])
        .take(MAX_PART)
        .read_to_end(&mut out)
        .map_err(|_| damaged())?;
    Ok(out)
}

/// Small archives for the tests of this and other modules.
#[cfg(test)]
pub mod sample {
    use std::io::Write;

    pub fn plist(version: &str, build: &str, products: &[&str]) -> String {
        let list: String = products
            .iter()
            .map(|p| format!("<string>{p}</string>"))
            .collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
             <key>ProductVersion</key><string>{version}</string>\
             <key>ProductBuildVersion</key><string>{build}</string>\
             <key>SupportedProductTypes</key><array>{list}</array></dict></plist>"
        )
    }

    /// `zip64` writes sizes and offsets the way archives over 4 GB do.
    pub fn archive(files: &[(&str, &[u8])], zip64: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut dir = Vec::new();
        for (name, data) in files {
            let mut enc =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(data).unwrap();
            let packed = enc.finish().unwrap();
            let offset = out.len() as u64;
            let sizes = |full: u32, size: u32| [size.to_le_bytes(), full.to_le_bytes()].concat();

            out.extend(b"PK\x03\x04\x2d\0\0\0\x08\0\0\0\0\0\0\0\0\0");
            out.extend(sizes(data.len() as u32, packed.len() as u32));
            out.extend((name.len() as u16).to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend(name.as_bytes());
            out.extend(&packed);

            let mut extra = Vec::new();
            if zip64 {
                extra.extend(1u16.to_le_bytes());
                extra.extend(24u16.to_le_bytes());
                extra.extend((data.len() as u64).to_le_bytes());
                extra.extend((packed.len() as u64).to_le_bytes());
                extra.extend(offset.to_le_bytes());
            }
            dir.extend(b"PK\x01\x02\x2d\0\x2d\0\0\0\x08\0\0\0\0\0\0\0\0\0");
            if zip64 {
                dir.extend(sizes(u32::MAX, u32::MAX));
            } else {
                dir.extend(sizes(data.len() as u32, packed.len() as u32));
            }
            dir.extend((name.len() as u16).to_le_bytes());
            dir.extend((extra.len() as u16).to_le_bytes());
            dir.extend([0; 10]);
            dir.extend((if zip64 { u32::MAX } else { offset as u32 }).to_le_bytes());
            dir.extend(name.as_bytes());
            dir.extend(&extra);
        }
        let start = out.len() as u64;
        out.extend(&dir);
        if zip64 {
            let record = out.len() as u64;
            out.extend(b"PK\x06\x06");
            out.extend(44u64.to_le_bytes());
            out.extend([0; 12]);
            out.extend((files.len() as u64).to_le_bytes());
            out.extend((files.len() as u64).to_le_bytes());
            out.extend((dir.len() as u64).to_le_bytes());
            out.extend(start.to_le_bytes());
            out.extend(b"PK\x06\x07\0\0\0\0");
            out.extend(record.to_le_bytes());
            out.extend(1u32.to_le_bytes());
        }
        out.extend(b"PK\x05\x06\0\0\0\0");
        let count = if zip64 { u16::MAX } else { files.len() as u16 };
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend((if zip64 { u32::MAX } else { dir.len() as u32 }).to_le_bytes());
        out.extend((if zip64 { u32::MAX } else { start as u32 }).to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out
    }

    pub fn ipsw(version: &str, build: &str, products: &[&str]) -> Vec<u8> {
        archive(
            &[
                ("Firmware/dfu/iBSS.im4p", &[7; 5000]),
                ("Restore.plist", plist(version, build, products).as_bytes()),
            ],
            false,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, data: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("obsidia-{}-{name}", std::process::id()));
        std::fs::write(&path, data).unwrap();
        path
    }

    #[test]
    fn reads_version_and_devices() {
        let expected = IpswInfo {
            version: "18.2".into(),
            build: "22C152".into(),
            products: vec!["iPhone15,2".into(), "iPhone15,3".into()],
            unpacked: 99,
        };
        let plist = sample::plist("18.2", "22C152", &["iPhone15,2", "iPhone15,3"]);
        for zip64 in [false, true] {
            for name in ["Restore.plist", "BuildManifest.plist"] {
                let data = sample::archive(&[("a.dmg", &[1; 99]), (name, plist.as_bytes())], zip64);
                let path = file(&format!("{zip64}-{name}.ipsw"), &data);
                assert_eq!(read(&path).unwrap(), expected, "zip64: {zip64}, {name}");
                std::fs::remove_file(path).unwrap();
            }
        }
    }

    #[test]
    fn notices_incomplete_and_foreign_files() {
        let whole = sample::ipsw("18.2", "22C152", &["iPhone15,2"]);
        // every length a copy could have stopped at, and no panic on the way
        for len in 0..whole.len() {
            let path = file("cut.ipsw", &whole[..len]);
            assert!(read(&path).is_err(), "cut at {len}");
        }
        let path = file(
            "foreign.ipsw",
            &sample::archive(&[("a.txt", b"hello")], false),
        );
        assert!(read(&path).unwrap_err().to_string().contains("not an iOS"));
        std::fs::remove_file(path).unwrap();
        let _ = std::fs::remove_file(file("cut.ipsw", b""));
    }

    #[test]
    fn survives_damaged_directories() {
        let whole = sample::archive(
            &[(
                "Restore.plist",
                sample::plist("18.2", "22C152", &["iPhone15,2"]).as_bytes(),
            )],
            true,
        );
        for at in 0..whole.len() {
            let mut data = whole.clone();
            data[at] ^= 0xff;
            let path = file("flipped.ipsw", &data);
            let _ = read(&path); // must not panic or use up the memory
        }
        let _ = std::fs::remove_file(file("flipped.ipsw", b""));
    }
}
