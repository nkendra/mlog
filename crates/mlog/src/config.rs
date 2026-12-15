//! Where settings and remembered state live, and the platform's monospace fonts.
//!
//! The files are `settings.toml` in the platform config folder and `state.toml` in its data
//! folder (on macOS both are `~/Library/Application Support/mlog`). `MLOG_CONFIG_DIR` puts
//! both in one folder instead, for tests and portable setups.

use std::path::{Path, PathBuf};

use mlog_core::settings::{self, AppState, Settings};

/// Where to load and save. A store with no paths keeps everything in memory (tests).
#[derive(Clone, Debug, Default)]
pub struct Store {
    pub settings: Option<PathBuf>,
    pub state: Option<PathBuf>,
}

impl Store {
    /// The user's real files.
    pub fn default_location() -> Store {
        if let Some(dir) = std::env::var_os("MLOG_CONFIG_DIR") {
            return Store::in_dir(Path::new(&dir));
        }
        match directories::ProjectDirs::from_path(PathBuf::from("mlog")) {
            Some(dirs) => Store {
                settings: Some(dirs.config_dir().join("settings.toml")),
                state: Some(dirs.data_local_dir().join("state.toml")),
            },
            None => Store::default(),
        }
    }

    pub fn in_dir(dir: &Path) -> Store {
        Store {
            settings: Some(dir.join("settings.toml")),
            state: Some(dir.join("state.toml")),
        }
    }

    /// The settings, and a message if the file couldn't be read.
    pub fn load_settings(&self) -> (Settings, Option<String>) {
        let Some(path) = &self.settings else {
            return (Settings::default(), None);
        };
        match settings::load::<Settings>(path) {
            Ok(mut s) => {
                s.sanitize();
                (s, None)
            }
            Err(err) => (
                Settings::default(),
                Some(format!("Settings not loaded, using defaults. {err}")),
            ),
        }
    }

    pub fn load_state(&self) -> AppState {
        // Remembered state is a convenience: if it can't be read, start afresh.
        self.state
            .as_ref()
            .and_then(|p| settings::load(p).ok())
            .unwrap_or_default()
    }

    pub fn save_settings(&self, value: &Settings) -> Result<(), String> {
        match &self.settings {
            Some(path) => settings::save(path, value)
                .map_err(|e| format!("Can't save settings to {}: {e}", path.display())),
            None => Ok(()),
        }
    }

    pub fn save_state(&self, value: &AppState) -> Result<(), String> {
        match &self.state {
            Some(path) => settings::save(path, value)
                .map_err(|e| format!("Can't save state to {}: {e}", path.display())),
            None => Ok(()),
        }
    }
}

/// Monospace fonts this system has, as (name, file).
pub fn system_monospace_fonts() -> Vec<(&'static str, PathBuf)> {
    platform::MONOSPACE_FONTS
        .iter()
        .map(|(name, path)| (*name, PathBuf::from(path)))
        .filter(|(_, path)| path.is_file())
        .collect()
}

#[cfg(target_os = "macos")]
mod platform {
    pub const MONOSPACE_FONTS: &[(&str, &str)] = &[
        ("Menlo", "/System/Library/Fonts/Menlo.ttc"),
        ("Monaco", "/System/Library/Fonts/Monaco.ttf"),
        ("SF Mono", "/System/Library/Fonts/SFNSMono.ttf"),
        (
            "Courier New",
            "/System/Library/Fonts/Supplemental/Courier New.ttf",
        ),
    ];
}

#[cfg(target_os = "linux")]
mod platform {
    pub const MONOSPACE_FONTS: &[(&str, &str)] = &[
        (
            "DejaVu Sans Mono",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        ),
        (
            "Liberation Mono",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
        ),
        (
            "Ubuntu Mono",
            "/usr/share/fonts/truetype/ubuntu/UbuntuMono-R.ttf",
        ),
    ];
}

#[cfg(target_os = "windows")]
mod platform {
    pub const MONOSPACE_FONTS: &[(&str, &str)] = &[
        ("Consolas", "C:\\Windows\\Fonts\\consola.ttf"),
        ("Cascadia Mono", "C:\\Windows\\Fonts\\CascadiaMono.ttf"),
        ("Courier New", "C:\\Windows\\Fonts\\cour.ttf"),
    ];
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod platform {
    pub const MONOSPACE_FONTS: &[(&str, &str)] = &[];
}
