//! Skills: folders holding a `SKILL.md` — a short header naming the skill
//! and saying when it applies, then the guidance itself.
//!
//! Two places hold them. The app's own skills ship inside the app and are
//! read where they are; nobody edits them. The user's skills live in the
//! data root's `skills` folder, and one there with a bundled skill's name
//! is used in its place. Both are read from disk whenever they are needed,
//! so a skill the user adds or edits applies from the next request.

mod header;

use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::storage::sessions::SkillHints;

pub use header::Header;

/// The skill file's name inside each skill folder.
pub const SKILL_FILE: &str = "SKILL.md";
/// The largest skill file or reference file read, in bytes.
pub const MAX_FILE_BYTES: u64 = 256 * 1024;
pub const MAX_NAME_CHARS: usize = 64;
pub const MAX_DESCRIPTION_CHARS: usize = 1024;
/// At most this many skills are named in one message's note.
pub const MAX_HINTS: usize = 3;

/// Where skills are read from.
#[derive(Debug, Clone, Default)]
pub struct SkillDirs {
    /// The skills that ship with the app. `None` when the app's resources
    /// could not be found, and in tests that need none.
    pub bundled: Option<PathBuf>,
    /// The user's own skills.
    pub user: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum Origin {
    Bundled,
    User,
}

/// A skill that can be offered to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub keywords: Vec<String>,
    pub origin: Origin,
    pub dir: PathBuf,
}

/// One row of the Skills pane: every folder found, usable or not.
#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct SkillSummary {
    /// The folder's name, which is the skill's name when it is usable.
    pub name: String,
    pub description: String,
    pub origin: Origin,
    /// A bundled skill the user has a skill of the same name for.
    pub replaced: bool,
    /// Why this folder is not offered to the model.
    #[ts(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// Everything found in both places.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    /// The skills offered to the model: the user's, then the bundled ones
    /// the user has not replaced, each group by name.
    pub skills: Vec<Skill>,
    /// Every folder found, for the Skills pane.
    pub summaries: Vec<SkillSummary>,
}

impl Catalog {
    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.name == name)
    }

    /// The skills `message` asks for by name (`/weekly-report`) and the
    /// others whose keywords it mentions, at most [`MAX_HINTS`] of each,
    /// in catalog order.
    pub fn hints_for(&self, message: &str) -> SkillHints {
        let lower = message.to_lowercase();
        let named: Vec<String> = self
            .skills
            .iter()
            .filter(|s| names(&lower, &s.name))
            .map(|s| s.name.clone())
            .take(MAX_HINTS)
            .collect();
        let mentioned = self
            .skills
            .iter()
            .filter(|s| !named.contains(&s.name))
            .filter(|s| s.keywords.iter().any(|k| mentions(&lower, k)))
            .map(|s| s.name.clone())
            .take(MAX_HINTS)
            .collect();
        SkillHints { named, mentioned }
    }
}

/// What the Skills pane shows: every skill found in both places.
pub fn listing(dirs: &SkillDirs) -> Vec<SkillSummary> {
    load(dirs).summaries
}

/// One listed skill, whole, for the Skills pane to show.
#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct SkillText {
    /// The guidance, with the header taken off. The file as it stands
    /// when its header cannot be read, so a skill that is not used can
    /// still be looked at.
    pub text: String,
    /// The other files in the skill's folder, relative to it.
    pub files: Vec<String>,
}

/// The folder of a listed skill. The name must be one plain folder name:
/// a row of the pane, never a path.
pub fn folder_of(dirs: &SkillDirs, origin: Origin, name: &str) -> Result<PathBuf, String> {
    let plain = !name.starts_with('.')
        && matches!(
            Path::new(name).components().collect::<Vec<_>>()[..],
            [Component::Normal(_)]
        );
    let root = match origin {
        Origin::Bundled => dirs.bundled.as_ref(),
        Origin::User => Some(&dirs.user),
    };
    root.filter(|_| plain)
        .map(|d| d.join(name))
        .filter(|d| d.is_dir())
        .ok_or_else(|| format!("There is no skill named {name} there."))
}

/// A listed skill's guidance and the names of its other files: any row
/// of the pane, used or not, replaced or not.
pub fn shown(dirs: &SkillDirs, origin: Origin, name: &str) -> Result<SkillText, String> {
    let dir = folder_of(dirs, origin, name)?;
    let whole = read_text(&dir.join(SKILL_FILE))
        .map_err(|e| format!("The {name} skill couldn't be read: {e}."))?;
    let text = match header::split(&whole) {
        Ok((_, body)) => body.trim().to_string(),
        Err(_) => whole,
    };
    Ok(SkillText {
        text,
        files: files_beside(&dir),
    })
}

/// Copy a bundled skill into the user's skills, where it can be edited
/// and is used in place of the bundled one. Refused when the user already
/// has a skill of that name: a copy never overwrites their work.
pub fn duplicate_bundled(dirs: &SkillDirs, name: &str) -> Result<(), String> {
    check_name(name)?;
    let source = dirs
        .bundled
        .as_ref()
        .map(|d| d.join(name))
        .filter(|d| d.join(SKILL_FILE).is_file())
        .ok_or_else(|| format!("There is no built-in skill named {name}."))?;
    let target = dirs.user.join(name);
    if target.exists() {
        return Err(format!("You already have a skill named {name}."));
    }
    std::fs::create_dir_all(&dirs.user).map_err(|e| e.to_string())?;
    // Copied under a hidden name, then renamed: a copy cut short never
    // shows up as a skill.
    let staging = dirs.user.join(format!(".{name}.copying"));
    let _ = std::fs::remove_dir_all(&staging);
    let copied = (|| -> std::io::Result<()> {
        for entry in walkdir::WalkDir::new(&source) {
            let entry = entry.map_err(std::io::Error::other)?;
            let rel = entry
                .path()
                .strip_prefix(&source)
                .map_err(std::io::Error::other)?;
            let to = staging.join(rel);
            if entry.file_type().is_dir() {
                std::fs::create_dir_all(&to)?;
            } else if entry.file_type().is_file() {
                std::fs::copy(entry.path(), &to)?;
            }
        }
        std::fs::rename(&staging, &target)
    })();
    copied.map_err(|e| {
        let _ = std::fs::remove_dir_all(&staging);
        format!("The {name} skill couldn't be copied: {e}")
    })
}

/// Read both places. Never fails: a folder that cannot be read is simply
/// absent, and a skill that cannot be used is listed with the reason.
pub fn load(dirs: &SkillDirs) -> Catalog {
    let user = scan(&dirs.user, Origin::User);
    let bundled = dirs
        .bundled
        .as_deref()
        .map(|d| scan(d, Origin::Bundled))
        .unwrap_or_default();

    let mut catalog = Catalog::default();
    // A user folder replaces the bundled skill of its name even when the
    // user's copy is broken: the user meant to replace it, and the pane
    // says what is wrong with their copy.
    let replaced = |name: &str| user.iter().any(|(folder, _)| folder == name);
    for (folder, found) in &user {
        push(&mut catalog, folder, found, Origin::User);
    }
    for (folder, found) in &bundled {
        if replaced(folder) {
            if let Ok(skill) = found {
                catalog.summaries.push(summary(skill, true));
            }
            continue;
        }
        push(&mut catalog, folder, found, Origin::Bundled);
    }
    catalog
}

fn push(catalog: &mut Catalog, folder: &str, found: &Result<Skill, String>, origin: Origin) {
    match found {
        Ok(skill) => {
            catalog.summaries.push(summary(skill, false));
            catalog.skills.push(skill.clone());
        }
        Err(problem) => catalog.summaries.push(SkillSummary {
            name: folder.to_string(),
            description: String::new(),
            origin,
            replaced: false,
            problem: Some(problem.clone()),
        }),
    }
}

fn summary(skill: &Skill, replaced: bool) -> SkillSummary {
    SkillSummary {
        name: skill.name.clone(),
        description: skill.description.clone(),
        origin: skill.origin,
        replaced,
        problem: None,
    }
}

/// Every visible folder in `dir`, by name, each read as a skill.
fn scan(dir: &Path, origin: Origin) -> Vec<(String, Result<Skill, String>)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, Result<Skill, String>)> = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let folder = e.file_name().to_str()?.to_string();
            (!folder.starts_with('.')).then_some(folder)
        })
        .map(|folder| {
            let read = read_skill(&dir.join(&folder), &folder, origin);
            (folder, read)
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

fn read_skill(dir: &Path, folder: &str, origin: Origin) -> Result<Skill, String> {
    let text = read_text(&dir.join(SKILL_FILE)).map_err(|e| match e {
        ReadError::Missing => format!("There is no {SKILL_FILE} in this folder."),
        other => format!("{SKILL_FILE}: {other}"),
    })?;
    let (header, _) = header::split(&text)?;
    let name = header.name.clone().unwrap_or_default();
    check_name(&name)?;
    if name != folder {
        return Err(format!(
            "The skill's name, {name}, doesn't match its folder's name, {folder}."
        ));
    }
    let description = header.description.clone().unwrap_or_default();
    check_description(&description)?;
    Ok(Skill {
        name,
        description,
        keywords: header.keywords(),
        origin,
        dir: dir.to_path_buf(),
    })
}

/// A skill name: lowercase letters, digits, and single hyphens between
/// them, at most [`MAX_NAME_CHARS`]. Being safe as a folder name follows.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("The skill has no name.".into());
    }
    let well_formed = name.len() <= MAX_NAME_CHARS
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--");
    if well_formed {
        Ok(())
    } else {
        Err(format!(
            "The name {name:?} isn't usable: a skill's name is lowercase letters, digits, and \
             single hyphens, up to {MAX_NAME_CHARS} characters, like weekly-report."
        ))
    }
}

pub fn check_description(description: &str) -> Result<(), String> {
    if description.trim().is_empty() {
        return Err("The skill has no description.".into());
    }
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(format!(
            "The description is longer than {MAX_DESCRIPTION_CHARS} characters."
        ));
    }
    if description.contains(['<', '>']) {
        return Err("The description can't contain < or >.".into());
    }
    Ok(())
}

#[derive(Debug)]
pub enum ReadError {
    Missing,
    TooLarge,
    NotText,
    Io(std::io::Error),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Missing => write!(f, "the file isn't there"),
            ReadError::TooLarge => {
                write!(f, "the file is larger than {} KB", MAX_FILE_BYTES / 1024)
            }
            ReadError::NotText => write!(f, "the file isn't UTF-8 text"),
            ReadError::Io(e) => write!(f, "{e}"),
        }
    }
}

fn read_text(path: &Path) -> Result<String, ReadError> {
    let meta = std::fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ReadError::Missing,
        _ => ReadError::Io(e),
    })?;
    if !meta.is_file() {
        return Err(ReadError::Missing);
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(ReadError::TooLarge);
    }
    let bytes = std::fs::read(path).map_err(ReadError::Io)?;
    String::from_utf8(bytes).map_err(|_| ReadError::NotText)
}

/// The guidance of a skill: its file with the header taken off.
pub fn read_body(skill: &Skill) -> Result<String, String> {
    let text = read_text(&skill.dir.join(SKILL_FILE))
        .map_err(|e| format!("The {} skill couldn't be read: {e}.", skill.name))?;
    let (_, body) = header::split(&text)?;
    Ok(body.trim().to_string())
}

/// A file inside a skill's folder, by its path relative to that folder.
/// Nothing outside the folder is reachable: the path must be relative,
/// may not climb, and must still be inside once links are followed.
pub fn read_file(skill: &Skill, relative: &str) -> Result<String, String> {
    let rel = Path::new(relative);
    let plain = !relative.is_empty()
        && rel
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    let refused = || {
        format!(
            "{relative} isn't a file in the {} skill. Give a path inside the skill's folder, \
             as listed in the files the skill named.",
            skill.name
        )
    };
    if !plain {
        return Err(refused());
    }
    let root = skill.dir.canonicalize().map_err(|_| refused())?;
    let path = root.join(rel).canonicalize().map_err(|_| refused())?;
    if !path.starts_with(&root) {
        return Err(refused());
    }
    read_text(&path).map_err(|e| match e {
        ReadError::Missing => refused(),
        other => format!(
            "{relative} in the {} skill couldn't be read: {other}.",
            skill.name
        ),
    })
}

/// The files beside a skill's own file, relative to its folder, for the
/// model to load on demand. Hidden entries are left out.
pub fn other_files(skill: &Skill) -> Vec<String> {
    files_beside(&skill.dir)
}

fn files_beside(dir: &Path) -> Vec<String> {
    let mut files: Vec<String> = walkdir::WalkDir::new(dir)
        .max_depth(3)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| {
            let rel = e.path().strip_prefix(dir).ok()?;
            let rel = rel.to_str()?.to_string();
            (rel != SKILL_FILE).then_some(rel)
        })
        .collect();
    files.sort();
    files.truncate(100);
    files
}

/// The text a skill saved by the model is written as. Its header is
/// composed here, so it always reads back.
pub fn compose(name: &str, description: &str, keywords: &[String], body: &str) -> String {
    let mut text = format!(
        "---\nname: {name}\ndescription: {}\n",
        header::quote(&one_line(description))
    );
    if !keywords.is_empty() {
        text.push_str(&format!(
            "metadata:\n  keywords: {}\n",
            header::quote(&one_line(&keywords.join(", ")))
        ));
    }
    text.push_str("---\n\n");
    text.push_str(body.trim());
    text.push('\n');
    text
}

/// `text` with every run of whitespace, line breaks included, as one space.
pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Does `message` (already lowercase) ask for the skill `name` by name:
/// a slash and the name, standing as a word of its own? A path that
/// passes through a folder of that name does not count.
fn names(message: &str, name: &str) -> bool {
    let wanted = format!("/{name}");
    message.match_indices(&wanted).any(|(at, _)| {
        let starts = message[..at]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || "([\"'`".contains(c));
        let mut rest = message[at + wanted.len()..].chars();
        let ends = match rest.next() {
            None => true,
            Some(c) if c.is_alphanumeric() || "-_/".contains(c) => false,
            Some('.') => !rest.next().is_some_and(char::is_alphanumeric),
            Some(_) => true,
        };
        starts && ends
    })
}

/// Does `message` (already lowercase) mention `keyword`? A keyword is a
/// word or phrase, matched whole; one starting with a dot is a file
/// extension and matches at the end of a name, as in `budget.xlsx`.
fn mentions(message: &str, keyword: &str) -> bool {
    let keyword = keyword.trim().to_lowercase();
    if keyword.is_empty() {
        return false;
    }
    let is_word = |c: char| c.is_alphanumeric();
    message.match_indices(&keyword).any(|(at, _)| {
        let before = message[..at].chars().next_back();
        let after = message[at + keyword.len()..].chars().next();
        let starts = keyword.starts_with('.') || !before.is_some_and(is_word);
        starts && !after.is_some_and(is_word)
    })
}

#[cfg(test)]
mod tests;
