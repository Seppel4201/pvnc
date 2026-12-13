//! Viewer preferences, stored next to the identity in the config folder.

use std::path::{Path, PathBuf};

use anyhow::Result;
use pvnc_viewer::KeyboardMode;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Keyboard {
    /// Send characters: this computer's layout counts (e.g. QWERTZ)
    #[default]
    Text,
    /// Send key positions: the target's layout counts (for games)
    Scancode,
}

impl Keyboard {
    pub fn mode(self) -> KeyboardMode {
        match self {
            Self::Text => KeyboardMode::Text,
            Self::Scancode => KeyboardMode::Scancode,
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Self::Text => "Characters (keyboard layout of this computer)",
            Self::Scancode => "Key positions (keyboard layout of the target)",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub keyboard: Keyboard,
    /// Extra networks for the scan (other VLANs), e.g. "192.168.20.0/24".
    pub scan_nets: Vec<String>,
    /// Last direct connection: target address and user name (never the password).
    pub direct_target: String,
    pub direct_user: String,
    /// Host: do not follow the version of a newer viewer.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_auto_update: bool,
}

fn path(dir: &Path) -> PathBuf {
    dir.join("settings.json")
}

impl Settings {
    /// Missing or unreadable settings fall back to the defaults.
    pub fn load(dir: &Path) -> Self {
        std::fs::read(path(dir))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        std::fs::write(path(dir), serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_defaults() {
        let dir = std::env::temp_dir().join(format!("pvnc-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(Settings::load(&dir).keyboard, Keyboard::Text);
        Settings {
            keyboard: Keyboard::Scancode,
            scan_nets: vec!["192.168.20.0/24".into()],
            ..Default::default()
        }
        .save(&dir)
        .unwrap();
        let s = Settings::load(&dir);
        assert_eq!(s.keyboard, Keyboard::Scancode);
        assert_eq!(s.scan_nets, ["192.168.20.0/24"]);
        std::fs::write(path(&dir), b"{kaputt").unwrap();
        assert_eq!(Settings::load(&dir).keyboard, Keyboard::Text);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
