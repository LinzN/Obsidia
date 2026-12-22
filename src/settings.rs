//! User settings, stored as JSON in the config folder.

use crate::download::write_error;
use crate::i18n::{tr, trf};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Delete downloaded firmware once Apple stops signing it.
    pub auto_clean: bool,
    /// Look for a new Obsidia version on start-up.
    pub check_updates: bool,
    /// Retry a failed restore automatically once the device is back.
    pub auto_retry: bool,
    /// Custom firmware folder; `None` = Documents/Obsidia/Firmware.
    pub firmware_dir: Option<PathBuf>,
    /// Custom backup folder; `None` = Documents/Obsidia/Backups.
    pub backup_dir: Option<PathBuf>,
    /// Download the newest signed firmware for connected devices in the
    /// background, so it is ready when needed.
    pub auto_download: bool,
    /// "en", "de" or empty for the system language.
    pub language: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto_clean: false,
            check_updates: true,
            auto_retry: true,
            firmware_dir: None,
            backup_dir: None,
            auto_download: false,
            language: String::new(),
        }
    }
}

fn path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("obsidia").join("settings.json"))
}

impl Settings {
    /// The saved settings, and what to tell the user if they are unusable.
    pub fn load() -> (Self, Option<String>) {
        path().map_or_else(Default::default, |p| Self::load_from(&p))
    }

    fn load_from(path: &Path) -> (Self, Option<String>) {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Default::default(),
            Err(e) => {
                let problem = trf("The settings can't be read: {}", &[&e]);
                return (Self::default(), Some(problem));
            }
        };
        match serde_json::from_str(&text) {
            Ok(settings) => (settings, None),
            Err(e) => {
                // keep it, saving would overwrite it
                let copy = path.with_extension("json.broken");
                let _ = fs::rename(path, &copy);
                let problem = trf(
                    "The settings file was damaged ({}). Obsidia uses the default settings, the old file is {}.",
                    &[&e, &copy.display()],
                );
                (Self::default(), Some(problem))
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = path().ok_or_else(|| anyhow!(tr("Your user folder could not be found.")))?;
        self.save_to(&path)
    }

    /// Writes a new file and then replaces the old one, so the settings are
    /// never half-written.
    fn save_to(&self, path: &Path) -> Result<()> {
        let new = path.with_extension(format!("json.{}", std::process::id()));
        let json = serde_json::to_string_pretty(self)?;
        path.parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&new, json))
            .and_then(|()| fs::rename(&new, path))
            .map_err(|e| {
                let _ = fs::remove_file(&new);
                write_error(e, path)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_damaged_files() {
        let dir = std::env::temp_dir().join(format!("obsidia-settings-{}", std::process::id()));
        let path = dir.join("settings.json");
        assert_eq!(Settings::load_from(&path), (Settings::default(), None));

        let mine = Settings {
            auto_clean: true,
            language: "de".into(),
            ..Default::default()
        };
        mine.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path), (mine.clone(), None));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        // settings of an older version, without the newer entries
        fs::write(&path, "{\"auto_clean\": true}").unwrap();
        assert!(Settings::load_from(&path).0.auto_clean);

        // the computer was switched off while it was written
        fs::write(&path, "{\"auto_clean\": tr").unwrap();
        let (settings, problem) = Settings::load_from(&path);
        assert_eq!(settings, Settings::default());
        assert!(problem.unwrap().contains("damaged"));
        assert!(dir.join("settings.json.broken").is_file());
        fs::remove_dir_all(dir).unwrap();
    }
}
