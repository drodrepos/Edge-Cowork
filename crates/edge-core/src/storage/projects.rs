//! Projects: named containers for related tasks — a goal, its instructions,
//! and the folders that go with it. A session records the project it was
//! started in (`meta.project_id`); the project seeds the task's working
//! folders at creation (a snapshot — later edits to the project's folders
//! affect new tasks only, so a task's sandbox never moves under its
//! transcript) and its instructions join every run's prompt.
//!
//! Stored one directory per project (`projects/<id>/project.json`), unlike
//! the single profiles.json: the plan reserves the directory for per-project
//! artifacts to come.

use std::fs;

use serde::{Deserialize, Serialize};

use crate::storage::paths::DataRoot;
use crate::storage::sessions::StorageError;
use crate::storage::{new_id, now_ms};

/// Twice the profile cap: a project's instructions carry the goal and its
/// context, not just tone — but still bounded so a runaway file cannot
/// crowd the system prompt out of a small-context local model. The UI
/// shows the same limit.
pub const MAX_INSTRUCTIONS: usize = 4000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct Project {
    pub id: String,
    pub name: String,
    /// Joined to every run of the project's tasks, after the profile's.
    #[serde(default)]
    pub instructions: String,
    /// Canonical folder paths a new task in this project starts with.
    /// Project membership IS the standing permission here — these do not
    /// mirror into grants.json (the personal "Always allow" list), so
    /// revoking there never leaves a project silently re-granting.
    #[serde(default)]
    pub grants: Vec<String>,
    #[ts(type = "number")]
    pub created_at: u64,
}

impl Project {
    pub fn new(name: &str) -> Self {
        Self {
            id: new_id(),
            name: name.to_string(),
            instructions: String::new(),
            grants: Vec::new(),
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

/// A project directory whose file could not be read. Listed — not
/// silently skipped — so the sidebar can show it and offer removal: a
/// project that just vanished took its instructions out of every task's
/// runs with nothing on screen to act on (live run, 2026-08-23).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct DamagedProject {
    pub id: String,
    /// The read or parse error, for the row's tooltip.
    pub error: String,
}

/// What a scan of the projects folder found: the readable projects, and
/// the ones it could not read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct ProjectsListing {
    /// Sorted by name (case-insensitive) — the sidebar's order.
    pub projects: Vec<Project>,
    pub damaged: Vec<DamagedProject>,
}

/// Scan the projects folder. A damaged project never takes the app down
/// with it: the scan runs at boot, and propagating turned one truncated
/// file into an unrecoverable "could not start" screen with no way in to
/// delete it (fix-round review). Damaged entries are returned beside the
/// readable ones so the UI can show and remove them; the loud moment is
/// the one that DEPENDS on the file — get() reports damaged as damaged
/// (never "missing"), so a run in that project's tasks refuses by name. A
/// directory WITHOUT a project.json — a creation remnant, or a name the
/// id gate refuses — is not a project and is passed over quietly.
pub fn scan(root: &DataRoot) -> Result<ProjectsListing, StorageError> {
    let dir = root.projects_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ProjectsListing {
                projects: Vec::new(),
                damaged: Vec::new(),
            });
        }
        Err(e) => Err(e)?,
    };
    let mut projects = Vec::new();
    let mut damaged = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        match get(root, &id) {
            Ok(project) => projects.push(project),
            Err(StorageError::NotFound(_) | StorageError::InvalidId(_)) => {}
            Err(e) => {
                tracing::warn!(project = %id, error = %e, "a project's file cannot be read");
                damaged.push(DamagedProject {
                    id,
                    error: e.to_string(),
                });
            }
        }
    }
    projects.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    damaged.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(ProjectsListing { projects, damaged })
}

/// The readable projects only, name-sorted.
pub fn list(root: &DataRoot) -> Result<Vec<Project>, StorageError> {
    Ok(scan(root)?.projects)
}

/// A project id is DATA (it arrives over IPC and gets joined onto the
/// data root), so every entry point checks it is a single plain path
/// component. Unchecked, a ".." id resolved `project_dir` to the data
/// root itself and `delete` removed every session, backup, and setting
/// in one call (projects-unit review — the class the backup-id guard
/// already covers, now gated once in `storage::is_plain_name`).
fn checked_dir(root: &DataRoot, id: &str) -> Result<std::path::PathBuf, StorageError> {
    if !crate::storage::is_plain_name(id) {
        return Err(StorageError::InvalidId(id.to_string()));
    }
    Ok(root.project_dir(id))
}

pub fn get(root: &DataRoot, id: &str) -> Result<Project, StorageError> {
    let path = checked_dir(root, id)?.join("project.json");
    // Only an absent file means "no such project": reporting EACCES or a
    // parse failure as NotFound would make a damaged project silently
    // vanish (the log reader's thirteenth-round rule).
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(StorageError::NotFound(id.to_string()));
        }
        Err(e) => return Err(StorageError::Io(e)),
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn save(root: &DataRoot, project: &Project) -> Result<(), StorageError> {
    let dir = checked_dir(root, &project.id)?;
    fs::create_dir_all(&dir)?;
    crate::storage::write_json_atomic(&dir.join("project.json"), project)
}

/// Delete the project directory. Its tasks are untouched — they keep their
/// history and their `project_id` simply stops resolving, which every
/// reader tolerates (runs fall back to no project instructions, the
/// sidebar's project list no longer offers it). The UI's delete dialog
/// states exactly that, per the user's ruling (2026-08-23).
pub fn delete(root: &DataRoot, id: &str) -> Result<(), StorageError> {
    let dir = checked_dir(root, id)?;
    if !dir.exists() {
        return Err(StorageError::NotFound(id.to_string()));
    }
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn projects_round_trip_sorted_by_name() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());
        assert_eq!(list(&root).unwrap(), Vec::<Project>::new());

        let mut report = Project::new("quarterly Report");
        report.instructions = "Audience: the board.".into();
        report.grants = vec!["/g/reports".into()];
        let audit = Project::new("Audit");
        save(&root, &report).unwrap();
        save(&root, &audit).unwrap();

        let listed = list(&root).unwrap();
        assert_eq!(listed.len(), 2);
        // Case-insensitive name order, not creation order.
        assert_eq!(listed[0].name, "Audit");
        assert_eq!(listed[1], report);

        assert_eq!(get(&root, &audit.id).unwrap(), audit);

        delete(&root, &audit.id).unwrap();
        assert_eq!(list(&root).unwrap().len(), 1);
        assert!(matches!(
            get(&root, &audit.id),
            Err(StorageError::NotFound(_))
        ));
        assert!(matches!(
            delete(&root, &audit.id),
            Err(StorageError::NotFound(_))
        ));
    }

    /// A project id is DATA joined onto the data root: a hostile or
    /// corrupted one must not walk out of projects/. Unchecked, ".."
    /// resolved to the data root itself and delete() removed every
    /// session, backup, and setting in one call (projects-unit review —
    /// the same class the backup-id guard already covers).
    #[test]
    fn a_hostile_project_id_cannot_escape_the_projects_folder() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());
        std::fs::create_dir_all(root.projects_dir()).unwrap();
        std::fs::write(root.root().join("settings.json"), "{}").unwrap();

        assert!(delete(&root, "..").is_err());
        assert!(
            root.root().join("settings.json").exists(),
            "the data root survived the hostile delete"
        );
        assert!(get(&root, "..").is_err());

        let mut evil = Project::new("x");
        evil.id = "../evil".into();
        assert!(save(&root, &evil).is_err());
        assert!(!root.root().join("evil").exists());
    }

    /// A damaged project must never take the app down with it: list skips
    /// it (with a warning) so every other project and the whole boot still
    /// load — propagating turned one truncated file into an unrecoverable
    /// "could not start" screen with no way in to delete it (fix-round
    /// review). The loud moment is the one that DEPENDS on the file: get
    /// reports damaged as damaged, never as "missing", so a run in that
    /// project's tasks can refuse by name. A directory without a
    /// project.json — a creation remnant — is not a project either.
    #[test]
    fn a_damaged_project_is_skipped_from_the_list_but_reads_as_damaged() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());
        let ok = Project::new("ok");
        save(&root, &ok).unwrap();
        std::fs::create_dir_all(root.projects_dir().join("stray")).unwrap();
        assert_eq!(list(&root).unwrap().len(), 1);

        let bad = root.project_dir("bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("project.json"), "{broken").unwrap();
        let listed = scan(&root).unwrap();
        assert_eq!(listed.projects, vec![ok], "the damaged one is not fatal");
        // …and it is SEEN: listed as damaged with its error, so the UI can
        // show and remove it.
        assert_eq!(listed.damaged.len(), 1);
        assert_eq!(listed.damaged[0].id, "bad");
        assert!(listed.damaged[0].error.contains("json"));
        assert!(get(&root, "bad").is_err());
        assert!(
            !matches!(get(&root, "bad"), Err(StorageError::NotFound(_))),
            "damaged is not missing"
        );
    }

    #[test]
    fn oversized_instructions_are_truncated_with_a_marker() {
        let mut p = Project::new("Verbose");
        p.instructions = "x".repeat(MAX_INSTRUCTIONS + 500);
        let effective = p.effective_instructions();
        assert!(effective.ends_with("[truncated]"));
        assert!(effective.len() < p.instructions.len());

        p.instructions = "short".into();
        assert_eq!(p.effective_instructions(), "short");
    }
}
