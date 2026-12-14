//! Where the app keeps its files: `$XDG_CONFIG_HOME/pi-desktop/`.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub fn dir() -> PathBuf {
    std::env::var_os("PI_DESKTOP_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            pi_client::default_identity_path("desktop")
                .parent()
                .unwrap()
                .to_path_buf()
        })
}

pub fn identity_path() -> PathBuf {
    dir().join("desktop.json")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Settings {
    /// Relay WebSocket URL, e.g. `wss://relay.example.com/ws`.
    #[serde(default)]
    pub relay: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl Settings {
    fn path() -> PathBuf {
        dir().join("settings.json")
    }

    pub fn load() -> Self {
        let mut s: Settings = std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        if let Ok(r) = std::env::var("PI_RELAY_URL") {
            s.relay = r;
        }
        if let Ok(t) = std::env::var("PI_RELAY_TOKEN") {
            s.token = Some(t);
        }
        s
    }

    pub fn save(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(dir())?;
        std::fs::write(Self::path(), serde_json::to_string_pretty(self).unwrap())
    }
}
