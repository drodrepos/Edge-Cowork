//! What the tools that make and change office files share: the file name
//! checked against its kind, a new file never replacing one, a file an
//! office program has open left alone, the engine's credit taken out of
//! a new file, and the whole-call refusal.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{ToolCtx, ToolError, display_name};
use crate::office::markdown::Run;
use crate::office::picture::{self, MAX_PICTURE_BYTES, MAX_PICTURES_BYTES};
use crate::office::{OfficeError, Package, PartChanges, elements, parse_xml};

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
    let changes = credit_changes(pkg)?;
    pkg.rewrite(&changes)
}

/// The changes that take the credit out: the program's name removed, and
/// the author, last editor, and company emptied.
pub(super) fn credit_changes(pkg: &mut Package) -> Result<PartChanges, OfficeError> {
    let mut changes = Vec::new();
    if let Some(app) = pkg.part("docProps/app.xml")? {
        changes.push((
            "docProps/app.xml".to_string(),
            Some(emptied(&app, &["Company"], &["Application"])?.into_bytes()),
        ));
    }
    if let Some(core) = pkg.part("docProps/core.xml")? {
        changes.push((
            "docProps/core.xml".to_string(),
            Some(emptied(&core, &["creator", "lastModifiedBy"], &[])?.into_bytes()),
        ));
    }
    Ok(changes)
}

/// `xml` with the elements named in `empty` left empty and those named in
/// `remove` taken out.
fn emptied(xml: &str, empty: &[&str], remove: &[&str]) -> Result<String, OfficeError> {
    let doc = parse_xml(xml)?;
    let mut spans: Vec<(std::ops::Range<usize>, String)> = elements(doc.root_element())
        .filter_map(|n| {
            let name = n.tag_name().name();
            let r = n.range();
            if remove.contains(&name) {
                Some((r, String::new()))
            } else if empty.contains(&name) {
                let q: String = xml[r.start + 1..]
                    .chars()
                    .take_while(|c| !c.is_whitespace() && *c != '>' && *c != '/')
                    .collect();
                Some((r, format!("<{q}></{q}>")))
            } else {
                None
            }
        })
        .collect();
    spans.sort_by_key(|span| std::cmp::Reverse(span.0.start));
    let mut text = xml.to_string();
    for (range, with) in spans {
        text.replace_range(range, &with);
    }
    Ok(text)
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

/// Where a picture a new file names is: a path inside a working folder,
/// or a name beside the new file.
pub(super) fn picture_raw(src: &str, doc_raw: &str) -> String {
    if Path::new(src).is_absolute() {
        return src.to_string();
    }
    match Path::new(doc_raw).parent() {
        Some(dir) => dir.join(src).to_string_lossy().into_owned(),
        None => src.to_string(),
    }
}

/// A picture read from a working folder, as the engine takes it.
pub(super) struct Loaded {
    /// The file's bytes in base64.
    pub(super) data: String,
    /// "png" or "jpg".
    pub(super) kind: &'static str,
    pub(super) width: u32,
    pub(super) height: u32,
}

/// The pictures a new file takes, read and measured, with every reason
/// one cannot be used kept for the refusal.
pub(super) struct Pictures<'c> {
    ctx: &'c ToolCtx,
    doc_raw: &'c str,
    total: u64,
    pub(super) problems: Vec<String>,
}

impl<'c> Pictures<'c> {
    pub(super) fn new(ctx: &'c ToolCtx, doc_raw: &'c str) -> Self {
        Self {
            ctx,
            doc_raw,
            total: 0,
            problems: Vec::new(),
        }
    }

    /// The picture, or nothing when it cannot be placed (the reason is
    /// kept).
    pub(super) fn load(&mut self, src: &str) -> Option<Loaded> {
        let lower = src.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") || lower.contains("://") {
            self.problems.push(format!(
                "the picture {src}: pictures come from files in a working folder, not from the web"
            ));
            return None;
        }
        let raw = picture_raw(src, self.doc_raw);
        let path = match self.ctx.guard.resolve(&raw) {
            Ok(p) => p,
            Err(e) => {
                self.problems.push(format!("the picture {src}: {e}"));
                return None;
            }
        };
        let size = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => m.len(),
            _ => {
                self.problems.push(format!(
                    "the picture {src} is not a file in a working folder"
                ));
                return None;
            }
        };
        if size > MAX_PICTURE_BYTES {
            self.problems.push(format!(
                "the picture {src} is over {} MB; make a smaller copy first",
                MAX_PICTURE_BYTES / (1024 * 1024)
            ));
            return None;
        }
        self.total += size;
        if self.total > MAX_PICTURES_BYTES {
            self.problems.push(format!(
                "the pictures come to over {} MB together; use fewer or smaller ones",
                MAX_PICTURES_BYTES / (1024 * 1024)
            ));
            return None;
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                self.problems.push(format!("the picture {src}: {e}"));
                return None;
            }
        };
        match picture::measure(&bytes) {
            Ok(m) => Some(Loaded {
                data: picture::base64(&bytes),
                kind: m.kind.short(),
                width: m.width,
                height: m.height,
            }),
            Err(why) => {
                self.problems.push(format!("the picture {src} {why}"));
                None
            }
        }
    }
}

/// A run of text or a line break as the engine takes it; `None` for a
/// picture, which each tool places itself.
pub(super) fn text_run_json(run: &Run) -> Option<Value> {
    match run {
        Run::Text {
            text,
            bold,
            italic,
            strike,
            code,
            link,
        } => {
            let mut v = json!({"t": "text", "v": text});
            for (key, on) in [("b", bold), ("i", italic), ("s", strike), ("code", code)] {
                if *on {
                    v[key] = json!(true);
                }
            }
            if let Some(link) = link {
                v["link"] = json!(link);
            }
            Some(v)
        }
        Run::Break => Some(json!({"t": "br"})),
        Run::Image { .. } => None,
    }
}

/// Text quoted on a card: its line breaks as ` / `, its first 80
/// characters.
pub(super) fn quoted(text: &str) -> String {
    let flat = text.replace('\n', " / ");
    let short: String = flat.chars().take(80).collect();
    if flat.chars().count() > 80 {
        format!("\"{short}…\"")
    } else {
        format!("\"{short}\"")
    }
}
