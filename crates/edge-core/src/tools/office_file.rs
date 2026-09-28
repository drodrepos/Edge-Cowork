//! What the tools that make and change office files share: the file name
//! checked against its kind, a new file never replacing one, a file an
//! office program has open left alone, the engine's credit taken out of
//! a new file, and the whole-call refusal.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use super::{ToolCtx, ToolError, display_name};
use crate::office::{OfficeError, Package, elements, parse_xml};

pub(super) const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(super) fn failed(name: &str, e: OfficeError) -> ToolError {
    ToolError::Failed(format!("{name} {e}"))
}

pub(super) fn refused(lines: Vec<String>) -> ToolError {
    const SHOWN: usize = 20;
    let more = lines.len().saturating_sub(SHOWN);
    let mut text = format!(
        "Nothing was written. Fix these and send the whole call again:\n- {}",
        lines
            .iter()
            .take(SHOWN)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n- ")
    );
    if more > 0 {
        text.push_str(&format!("\n- and {more} more"));
    }
    ToolError::Failed(text)
}

/// The lock file an office program leaves beside a file it has open, if
/// there is one, and whether its name is shortened. Word drops the first
/// character of a name seven long before its extension, and the first two
/// of a longer one, so a shortened lock can as well belong to another
/// document whose name ends the same way; the other programs keep the
/// whole name.
fn lock_beside(path: &Path) -> Option<(String, bool)> {
    let (dir, name) = (path.parent()?, path.file_name()?.to_str()?);
    let word = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("docx"));
    let stem = path.file_stem()?.to_str()?.chars().count();
    let skip = match (word, stem) {
        (false, _) | (true, 0..=6) => 0,
        (true, 7) => 1,
        (true, _) => 2,
    };
    let owner: String = name.chars().skip(skip).collect();
    [
        (format!("~${owner}"), skip > 0),
        (format!(".~lock.{name}#"), false),
    ]
    .into_iter()
    .find(|(lock, _)| dir.join(lock).exists())
}

/// Refused while an office program has the file open.
pub(super) fn refuse_if_open(path: &Path, name: &str) -> Result<(), ToolError> {
    match lock_beside(path) {
        Some((lock, false)) => Err(ToolError::Failed(format!(
            "{name} is open in another program: its lock file, {lock}, is beside it. Ask the user to close it there, then try again. Do not remove the lock file yourself: if the user says the file is not open anywhere, tell them a program that quit unexpectedly left {lock} behind, and that they can remove it."
        ))),
        Some((lock, true)) => Err(ToolError::Failed(format!(
            "{name} may be open in Word: a Word lock file, {lock}, is beside it. It belongs to {name} or to another document in the same folder whose name ends the same way. Ask the user to close {name}, or that other document, in Word, then try again. Do not remove the lock file yourself. If the user says neither is open, tell them Word may have left {lock} behind when it quit unexpectedly: it is a hidden file in that folder, and once they are sure no document in the folder is open in Word, they can remove it."
        ))),
        None => Ok(()),
    }
}

/// The path resolved inside a working folder, with the extension its kind
/// takes.
pub(super) fn office_path(ctx: &ToolCtx, raw: &str, extension: &str) -> Result<PathBuf, ToolError> {
    let path = ctx.guard.resolve(raw)?;
    let fits = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(extension));
    if !fits {
        return Err(ToolError::InvalidArgs(format!(
            "{} does not end in .{extension}",
            display_name(raw)
        )));
    }
    Ok(path)
}

pub(super) fn already_exists(
    path: &Path,
    name: &str,
    create: &str,
    edit: &str,
) -> Option<ToolError> {
    path.symlink_metadata().is_ok().then(|| {
        ToolError::Failed(format!(
            "{name} already exists. {create} makes new files only: choose another name, or use {edit} to change this one."
        ))
    })
}

/// The engine's file with its metadata claiming no author and naming no
/// program: the user directed what went into it.
pub(super) fn without_credit(pkg: &mut Package) -> Result<Vec<u8>, OfficeError> {
    let mut changes = Vec::new();
    if let Some(app) = pkg.part("docProps/app.xml")? {
        let doc = parse_xml(&app)?;
        if let Some(node) =
            elements(doc.root_element()).find(|n| n.tag_name().name() == "Application")
        {
            let r = node.range();
            changes.push((
                "docProps/app.xml".to_string(),
                Some(format!("{}{}", &app[..r.start], &app[r.end..]).into_bytes()),
            ));
        }
    }
    if let Some(core) = pkg.part("docProps/core.xml")? {
        let doc = parse_xml(&core)?;
        let mut spans: Vec<(std::ops::Range<usize>, String)> = elements(doc.root_element())
            .filter(|n| matches!(n.tag_name().name(), "creator" | "lastModifiedBy"))
            .map(|n| {
                let r = n.range();
                let q: String = core[r.start + 1..]
                    .chars()
                    .take_while(|c| !c.is_whitespace() && *c != '>' && *c != '/')
                    .collect();
                (r, format!("<{q}></{q}>"))
            })
            .collect();
        spans.sort_by_key(|span| std::cmp::Reverse(span.0.start));
        let mut text = core.clone();
        for (range, with) in spans {
            text.replace_range(range, &with);
        }
        changes.push(("docProps/core.xml".to_string(), Some(text.into_bytes())));
    }
    pkg.rewrite(&changes)
}

pub(super) fn scratch(ctx: &ToolCtx, what: &str, extension: &str) -> Result<PathBuf, ToolError> {
    std::fs::create_dir_all(&ctx.tmp_dir).map_err(|e| ToolError::Io(e.to_string()))?;
    Ok(ctx
        .tmp_dir
        .join(format!("{what}-{}.{extension}", ulid::Ulid::new())))
}

/// Scratch files removed however the call ends.
pub(super) struct Scratch(pub(super) Vec<PathBuf>);

impl Drop for Scratch {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Write a new file, never over one that appeared meanwhile.
pub(super) fn write_new(
    path: &Path,
    raw: &str,
    bytes: &[u8],
    exists: impl Fn(&Path) -> Option<ToolError>,
) -> Result<(), ToolError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ToolError::Io(e.to_string()))?;
    }
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(exists(path).unwrap_or_else(|| ToolError::Io(e.to_string())));
        }
        Err(e) => return Err(ToolError::Io(format!("{raw}: {e}"))),
    };
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| ToolError::Io(format!("{raw}: {e}")))
}
