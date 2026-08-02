//! Profiles: named sets of custom instructions (Personal, Work, …). Every
//! session records the profile it ran under so the sidebar can filter by it.

use std::fs;

use serde::{Deserialize, Serialize};

use crate::storage::paths::DataRoot;
use crate::storage::sessions::StorageError;
use crate::storage::{new_id, now_ms};

/// Instructions are capped so a runaway file cannot crowd out the system
/// prompt on a small-context local model; the UI shows the same limit.
pub const MAX_INSTRUCTIONS: usize = 2000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct Profile {
    pub id: String,
    pub name: String,
    /// Prepended to every task run under this profile.
    #[serde(default)]
    pub instructions: String,
    #[ts(type = "number")]
    pub created_at: u64,
}

impl Profile {
    pub fn new(name: &str) -> Self {
        Self {
            id: new_id(),
            name: name.to_string(),
            instructions: String::new(),
            created_at: now_ms(),
        }
    }

    /// Instructions truncated to the cap, with a visible marker so the model
    /// (and the user) can tell something was cut.
    pub fn effective_instructions(&self) -> String {
        if self.instructions.len() <= MAX_INSTRUCTIONS {
            return self.instructions.clone();
        }
        let cut = (0..=MAX_INSTRUCTIONS)
            .rev()
            .find(|i| self.instructions.is_char_boundary(*i))
            .unwrap_or(0);
        format!("{}\n[truncated]", &self.instructions[..cut])
    }
}

pub fn load(root: &DataRoot) -> Result<Vec<Profile>, StorageError> {
    let path = root.root().join("profiles.json");
    match fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(StorageError::Io(e)),
    }
}

pub fn save(root: &DataRoot, profiles: &[Profile]) -> Result<(), StorageError> {
    fs::create_dir_all(root.root())?;
    let path = root.root().join("profiles.json");
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(profiles)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Load profiles, creating the default one on first run. The app always has
/// at least one profile so sessions never lack an owner.
pub fn load_or_init(root: &DataRoot) -> Result<Vec<Profile>, StorageError> {
    let mut profiles = load(root)?;
    if profiles.is_empty() {
        profiles.push(Profile::new("Personal"));
        save(root, &profiles)?;
    }
    Ok(profiles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn init_creates_one_default_profile_then_round_trips() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());

        let profiles = load_or_init(&root).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "Personal");

        // Idempotent: a second call does not add another default.
        assert_eq!(load_or_init(&root).unwrap().len(), 1);

        let mut updated = profiles.clone();
        updated.push(Profile::new("Work"));
        updated[0].instructions = "Prefer plain language.".into();
        save(&root, &updated).unwrap();
        assert_eq!(load(&root).unwrap(), updated);
    }

    #[test]
    fn oversized_instructions_are_truncated_with_a_marker() {
        let mut p = Profile::new("Verbose");
        p.instructions = "x".repeat(MAX_INSTRUCTIONS + 500);
        let effective = p.effective_instructions();
        assert!(effective.ends_with("[truncated]"));
        assert!(effective.len() < p.instructions.len());

        p.instructions = "short".into();
        assert_eq!(p.effective_instructions(), "short");
    }
}
