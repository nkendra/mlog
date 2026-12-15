//! Settings and remembered state, saved as TOML between runs. The app decides where the files
//! live (the platform's config and data folders); this module reads and writes them.
//!
//! - `settings.toml`: choices the user makes (font, theme, density, highlighters).
//! - `state.toml`: what mlog remembers by itself (open files, recent files with their
//!   positions, marks and search, and search history).

use std::io;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::decode::Encoding;
use crate::highlight::Rule;
use crate::search::Query;

/// Recent files remembered.
pub const MAX_RECENT: usize = 30;
/// Searches remembered.
pub const MAX_HISTORY: usize = 50;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    #[default]
    Comfortable,
    Compact,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Size of the text in the views, in points.
    pub font_size: f32,
    /// A monospace font file (`.ttf`, `.otf` or `.ttc`) for the views. `None` uses the built-in
    /// font.
    pub font_file: Option<PathBuf>,
    pub theme: Theme,
    pub density: Density,
    /// Started with no files, reopen the ones open last time.
    pub reopen_files: bool,
    pub highlighters: Vec<Rule>,
    pub packs: PackSettings,
    pub claude: ClaudeSettings,
}

/// Claude integration (`docs/architecture.md`, section 9). Off until the user turns it on,
/// with `mlog setup claude` or in Settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeSettings {
    /// `mlog mcp` answers only when this is on.
    pub enabled: bool,
    /// What is replaced by pseudonyms before anything is sent.
    pub redact: crate::redact::RedactSettings,
    /// Don't write the audit log of tool calls.
    pub no_audit: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PackSettings {
    /// Folders to look for packs in, in order (`~` is the home folder).
    pub paths: Vec<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            font_size: 13.0,
            font_file: None,
            theme: Theme::System,
            density: Density::Comfortable,
            reopen_files: true,
            highlighters: Vec::new(),
            packs: PackSettings::default(),
            claude: ClaudeSettings::default(),
        }
    }
}

impl Settings {
    pub const MIN_FONT_SIZE: f32 = 7.0;
    pub const MAX_FONT_SIZE: f32 = 40.0;

    /// Fixes values a hand-edited file may have got wrong.
    pub fn sanitize(&mut self) {
        if !self.font_size.is_finite() {
            self.font_size = Settings::default().font_size;
        }
        self.font_size = self
            .font_size
            .clamp(Settings::MIN_FONT_SIZE, Settings::MAX_FONT_SIZE);
    }
}

/// What mlog remembers about one file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileState {
    pub path: PathBuf,
    /// The first line on screen.
    pub top: u64,
    pub cursor: Option<u64>,
    pub follow: bool,
    pub search: Option<Query>,
    pub marks: Vec<u64>,
    /// An encoding the user chose for this file.
    pub encoding: Option<Encoding>,
    /// The file's length when last seen. If it is now shorter, the positions and marks are
    /// probably about other content, and are dropped.
    pub len: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppState {
    /// Files open at the end of the last run, in tab order.
    pub open: Vec<PathBuf>,
    pub active: usize,
    /// Most recent first.
    pub recent: Vec<FileState>,
    /// Searches, most recent first.
    pub history: Vec<String>,
}

impl AppState {
    /// Records a file's state as the most recent.
    pub fn remember(&mut self, file: FileState) {
        self.recent.retain(|f| f.path != file.path);
        self.recent.insert(0, file);
        self.recent.truncate(MAX_RECENT);
    }

    pub fn recall(&self, path: &Path) -> Option<&FileState> {
        self.recent.iter().find(|f| f.path == path)
    }

    /// Adds a search to the history, most recent first, without duplicates.
    pub fn add_search(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.history.retain(|h| h != text);
        self.history.insert(0, text.to_string());
        self.history.truncate(MAX_HISTORY);
    }
}

/// Reads a TOML file. A missing file gives the default. A file that doesn't parse is an error
/// that says where and why.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
        Err(err) => return Err(err),
    };
    toml::from_str(&text).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {}", path.display(), err.message()),
        )
    })
}

/// Writes a TOML file, through a temporary file and a rename so a crash never leaves half a
/// file. Creates the folder if needed.
pub fn save<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let text = toml::to_string_pretty(value).map_err(io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::highlight::Rgb;
    use crate::search::Mode;

    #[test]
    fn settings_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/settings.toml");
        assert_eq!(load::<Settings>(&path).unwrap(), Settings::default());
        let settings = Settings {
            font_size: 15.0,
            font_file: Some(PathBuf::from("/fonts/mono.ttf")),
            theme: Theme::Dark,
            density: Density::Compact,
            reopen_files: false,
            highlighters: vec![Rule {
                pattern: "ERROR|FATAL".into(),
                mode: Mode::Regex,
                ignore_case: true,
                foreground: Some(Rgb(255, 255, 255)),
                background: None,
                enabled: true,
            }],
            packs: PackSettings {
                paths: vec![PathBuf::from("~/packs")],
            },
            claude: ClaudeSettings {
                enabled: true,
                redact: crate::redact::RedactSettings {
                    custom: vec!["SITE-[0-9]+".into()],
                    ..Default::default()
                },
                no_audit: false,
            },
        };
        save(&path, &settings).unwrap();
        assert_eq!(load::<Settings>(&path).unwrap(), settings);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("foreground = \"#ffffff\""), "{text}");
    }

    #[test]
    fn partial_and_bad_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, "theme = \"light\"\n").unwrap();
        let settings: Settings = load(&path).unwrap();
        assert_eq!(settings.theme, Theme::Light);
        assert_eq!(settings.font_size, 13.0);

        std::fs::write(&path, "theme = \"purple\"\n").unwrap();
        let err = load::<Settings>(&path).unwrap_err();
        assert!(err.to_string().contains("settings.toml"), "{err}");

        let mut wild = Settings {
            font_size: 500.0,
            ..Settings::default()
        };
        wild.sanitize();
        assert_eq!(wild.font_size, Settings::MAX_FONT_SIZE);
    }

    #[test]
    fn state_remembers_recent_files() {
        let mut state = AppState::default();
        for i in 0..(MAX_RECENT + 5) {
            state.remember(FileState {
                path: PathBuf::from(format!("/logs/{i}.log")),
                top: i as u64,
                ..FileState::default()
            });
        }
        assert_eq!(state.recent.len(), MAX_RECENT);
        state.remember(FileState {
            path: PathBuf::from("/logs/20.log"),
            top: 99,
            cursor: Some(100),
            search: Some(Query::new("timeout")),
            marks: vec![3, 7],
            encoding: Some(Encoding::Latin1),
            ..FileState::default()
        });
        assert_eq!(state.recent[0].top, 99);
        assert_eq!(state.recent.len(), MAX_RECENT);
        assert_eq!(
            state.recall(Path::new("/logs/20.log")).unwrap().marks,
            [3, 7]
        );
        state.add_search("a");
        state.add_search("b");
        state.add_search("a");
        assert_eq!(state.history, ["a", "b"]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        save(&path, &state).unwrap();
        assert_eq!(load::<AppState>(&path).unwrap(), state);
    }
}
