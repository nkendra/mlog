//! Where settings and remembered state live, and the platform's monospace fonts.
//!
//! The files are `settings.toml` in the platform config folder and `state.toml` in its data
//! folder (on macOS both are `~/Library/Application Support/mlog`). `MLOG_CONFIG_DIR` puts
//! both in one folder instead, for tests and portable setups. Packs may go in `packs` in the
//! config folder, and object indexes are kept in the platform cache folder.

use std::path::{Path, PathBuf};

use mlog_core::pack::Packs;
use mlog_core::settings::{self, AppState, Settings};

/// Where to load and save. A store with no paths keeps everything in memory (tests).
#[derive(Clone, Debug, Default)]
pub struct Store {
    pub settings: Option<PathBuf>,
    pub state: Option<PathBuf>,
    /// The `packs` folder in the config folder.
    pub packs: Option<PathBuf>,
    /// Where object indexes are kept.
    pub cache: Option<PathBuf>,
    /// The data folder: findings and the audit log of Claude's tool calls.
    pub data: Option<PathBuf>,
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
                packs: Some(dirs.config_dir().join("packs")),
                cache: Some(dirs.cache_dir().to_path_buf()),
                data: Some(dirs.data_local_dir().to_path_buf()),
            },
            None => Store::default(),
        }
    }

    pub fn in_dir(dir: &Path) -> Store {
        Store {
            settings: Some(dir.join("settings.toml")),
            state: Some(dir.join("state.toml")),
            packs: Some(dir.join("packs")),
            cache: Some(dir.join("cache")),
            data: Some(dir.to_path_buf()),
        }
    }

    /// Where findings are kept.
    pub fn findings(&self) -> mlog_core::findings::Store {
        let dir = match &self.data {
            Some(dir) => dir.join("findings"),
            None => std::env::temp_dir().join("mlog-findings"),
        };
        mlog_core::findings::Store::new(dir)
    }

    /// The plugins and tools the user has trusted.
    pub fn trust(&self) -> mlog_core::plugin::Trust {
        let path = match &self.data {
            Some(dir) => dir.join("trusted-plugins.toml"),
            // Tests: nothing outlives the process.
            None => std::env::temp_dir()
                .join(format!("mlog-trusted-plugins-{}.toml", std::process::id())),
        };
        mlog_core::plugin::Trust::new(path)
    }

    /// A query workspace for plugins: no redaction, large pages.
    pub fn plugin_workspace(
        &self,
        packs: mlog_core::pack::Packs,
    ) -> Result<mlog_core::query::Workspace, String> {
        mlog_core::query::Workspace::new(mlog_core::query::Options {
            packs,
            objects_cache: self.objects_cache(),
            findings: self.findings(),
            redact: mlog_core::redact::RedactSettings::none(),
            limits: mlog_core::query::Limits::for_plugins(),
            index_wait: std::time::Duration::from_secs(3600),
            known_files: Vec::new(),
        })
    }

    /// The audit log of Claude's tool calls.
    pub fn audit_log(&self) -> Option<PathBuf> {
        self.data.as_ref().map(|d| d.join("audit.jsonl"))
    }

    /// Folders to look for packs in: the settings' `[packs] paths`, then `MLOG_PACK_PATH`,
    /// then the `packs` folder.
    pub fn pack_paths(&self, settings: &Settings) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = settings
            .packs
            .paths
            .iter()
            .map(|p| expand_home(p))
            .collect();
        if let Some(extra) = std::env::var_os("MLOG_PACK_PATH") {
            paths.extend(std::env::split_paths(&extra).filter(|p| !p.as_os_str().is_empty()));
        }
        paths.extend(self.packs.clone());
        paths
    }

    pub fn discover_packs(&self, settings: &Settings) -> Packs {
        Packs::discover(&self.pack_paths(settings))
    }

    /// Where object indexes are kept.
    pub fn objects_cache(&self) -> PathBuf {
        match &self.cache {
            Some(dir) => dir.join("objects"),
            None => std::env::temp_dir().join("mlog-objects"),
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

/// `~/x` to the home folder's `x`.
pub fn expand_home(path: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~")
        && let Some(home) = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf())
    {
        return home.join(rest);
    }
    path.to_path_buf()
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
