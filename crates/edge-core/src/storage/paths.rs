//! Data-root layout. All app data is self-contained under one directory.

use std::path::PathBuf;

pub const DATA_DIR_ENV: &str = "EDGE_DATA_DIR";

/// The app data root (`~/.edgecowork/` by default; `EDGE_DATA_DIR` overrides
/// — used by tests and dev builds to stay out of real user data).
#[derive(Debug, Clone)]
pub struct DataRoot(PathBuf);

impl DataRoot {
    /// Production resolution: env override, else `~/.edgecowork`.
    pub fn resolve() -> std::io::Result<Self> {
        if let Ok(dir) = std::env::var(DATA_DIR_ENV) {
            return Ok(Self(PathBuf::from(dir)));
        }
        let home = std::env::home_dir().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "cannot determine home directory",
            )
        })?;
        Ok(Self(home.join(".edgecowork")))
    }

    /// Explicit root (tests).
    pub fn at(root: PathBuf) -> Self {
        Self(root)
    }

    pub fn root(&self) -> &PathBuf {
        &self.0
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.0.join("sessions")
    }

    pub fn session_dir(&self, id: &str) -> PathBuf {
        self.sessions_dir().join(id)
    }

    pub fn index_path(&self) -> PathBuf {
        self.0.join("index.sqlite")
    }

    pub fn projects_dir(&self) -> PathBuf {
        self.0.join("projects")
    }

    pub fn project_dir(&self, id: &str) -> PathBuf {
        self.projects_dir().join(id)
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.0.join("skills")
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.0.join("tmp")
    }
}
