//! Where comrade keeps its files.
//!
//! | What                      | Default                                  |
//! | ------------------------- | ---------------------------------------- |
//! | Config                    | `~/.config/comrade/config.toml`          |
//! | Message cache             | `~/.local/share/comrade/cache.sqlite3`   |
//! | Lock file, log            | `~/.local/state/comrade/`                |
//! | Images you opened         | `~/.cache/comrade/images/`               |
//! | Refresh token (fallback)  | `~/.local/state/comrade/refresh-token`   |

use std::io;
use std::path::{Path, PathBuf};

use crate::{Error, Result};

#[derive(Debug, Clone)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl Paths {
    /// The XDG locations for the current user.
    pub fn from_env() -> Result<Self> {
        let dirs = directories::ProjectDirs::from("", "", "comrade")
            .ok_or_else(|| Error::Config("can't find your home directory".into()))?;
        Ok(Self {
            config_dir: dirs.config_dir().to_path_buf(),
            data_dir: dirs.data_dir().to_path_buf(),
            state_dir: dirs
                .state_dir()
                .unwrap_or(dirs.data_local_dir())
                .to_path_buf(),
            cache_dir: dirs.cache_dir().to_path_buf(),
        })
    }

    /// Everything under one directory; for tests.
    pub fn under(root: &Path) -> Self {
        Self {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn database(&self) -> PathBuf {
        self.data_dir.join("cache.sqlite3")
    }

    pub fn lock_file(&self) -> PathBuf {
        self.state_dir.join("comrade.lock")
    }

    pub fn token_file(&self) -> PathBuf {
        self.state_dir.join("refresh-token")
    }

    pub fn log_file(&self) -> PathBuf {
        self.state_dir.join("comrade.log")
    }

    /// Images from messages, downloaded to open them. Created (private)
    /// when the first one is.
    pub fn images_dir(&self) -> PathBuf {
        self.cache_dir.join("images")
    }

    /// Create the directories, readable only by you.
    pub fn create_dirs(&self) -> io::Result<()> {
        for dir in [&self.config_dir, &self.data_dir, &self.state_dir] {
            create_private_dir(dir)?;
        }
        Ok(())
    }
}

pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}
