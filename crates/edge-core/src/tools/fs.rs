//! Filesystem tools. Every path goes through the sandbox guard; deletion
//! goes through the Trasher (recoverable), never `remove_*`.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::sandbox::{PathGuard, SandboxError};
use crate::tools::trash::{self, TrashProposal};
use crate::tools::{
    ExecOpts, FileChange, Tool, ToolCtx, ToolError, display_name, opt_bool, opt_str, opt_u64,
    req_str,
};

const DEFAULT_READ_LIMIT: u64 = 1500;
const SEARCH_FILE_CAP_BYTES: u64 = 1_000_000;
const GLOB_MATCH_CAP: usize = 500;

/// Files at/above this size refuse a near-empty overwrite — that's an
/// effective deletion and must go through delete_path (approval + Trash).
const TRUNCATE_GUARD_MIN_EXISTING: u64 = 4096;
const TRUNCATE_GUARD_MAX_NEW: usize = 64;

pub(crate) fn schema(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

// ---------------------------------------------------------------- read_file

pub const READ_FILE: &str = "read_file";
pub const WRITE_FILE: &str = "write_file";

/// The result field carrying the digest of a whole file the tool has just
/// shown to, or written for, the model. The runtime reads it back off the
/// log to answer "is this file still the one the assistant saw" — see
/// [`crate::digest`]. Present ONLY when the tool has seen the file
/// entire: a truncated or offset read shows part of a file, and a part is
/// not something a whole-file write may be composed from.
///
/// It is the digest of the file's RAW BYTES, so it answers exactly one
/// question: has anything changed this file since. It does not say the
/// model was shown those bytes — `read_file` renders line-numbered text,
/// which drops carriage returns and any missing final newline — so a
/// model that writes back what it was shown can still change a CRLF file
/// to LF with this check satisfied. That is a faithfulness question for
/// write_file, not a staleness one, and it is recorded as open rather
/// than papered over here (twenty-first round).
pub const DIGEST: &str = "digest";

/// The tools whose results the read-before-overwrite rule reads.
///
/// A tool belongs here only if it records [`DIGEST`] whenever — and only
/// when — its call left the model holding the file ENTIRE. Matching on the
/// result shape instead (any result with a `path`) rested the rule on an
/// untyped convention: `list_dir` already matched it, and any later tool
/// returning a `path` would have started refusing writes by accident,
/// while one returning a field named `digest` for something else could
/// have licensed an overwrite of a file nobody read (twentieth round).
pub const DIGEST_RECORDING_TOOLS: &[&str] = &[READ_FILE, WRITE_FILE];

// `edit_file` is deliberately absent. A successful edit proves the model
// knew one unique substring, not the whole file, so recording a digest
// there would let a blind edit license a wholesale write. Leaving it out
// means the read before it still speaks: the file has CHANGED since that
// read, which is what the refusal then says — accurately, where the
// earlier shape said "you have not read all of it" about a file the
// assistant had read entirely (twentieth round).

pub struct ReadFile;

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &'static str {
        READ_FILE
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Read
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Read a text file from a working folder. Returns line-numbered content, total_lines, and how the file is punctuated (line_endings, final_newline) — the content field itself is rendered line by line, so it shows neither. Use offset/limit for large files; a read counts as having seen the whole file only when it starts at line 1 and returns truncated: false, which is what write_file requires before it will replace the file.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path inside a working folder"},
                    "offset": {"type": "integer", "description": "1-based line to start from"},
                    "limit": {"type": "integer", "description": "Max lines to return (default 1500)"}
                }),
                &["path"],
            ),
        }
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        opt_str(args, "path")
            .map(String::from)
            .into_iter()
            .collect()
    }
    fn summarize(&self, args: &Value) -> String {
        format!(
            "Read {}",
            opt_str(args, "path").map(display_name).unwrap_or("a file")
        )
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let raw = req_str(&args, "path")?;
        let path = ctx.guard.resolve(raw)?;
        let text = std::fs::read_to_string(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::InvalidData => ToolError::Failed(format!(
                "{} is not UTF-8 text, so read_file cannot show it. If it is a Word, Excel, PowerPoint, PDF, or CSV file, use read_document; text in another encoding must be re-saved as UTF-8 first",
                display_name(raw)
            )),
            _ => ToolError::Io(format!("{raw}: {e}")),
        })?;
        let offset = opt_u64(&args, "offset").unwrap_or(1).max(1) as usize;
        let limit = opt_u64(&args, "limit").unwrap_or(DEFAULT_READ_LIMIT) as usize;
        let total = text.lines().count();
        let body: String = text
            .lines()
            .enumerate()
            .skip(offset - 1)
            .take(limit)
            .map(|(i, l)| format!("{:>6}\t{l}\n", i + 1))
            .collect();
        // Saturating: both numbers come from the model, and a `limit` near
        // u64::MAX made this panic in debug and wrap to 0 in release —
        // which reported every non-empty file as truncated and so
        // suppressed the digest on every read (twentieth round).
        let truncated = offset.saturating_sub(1).saturating_add(limit) < total;
        let mut result = json!({
            "path": path.to_string_lossy(),
            "total_lines": total,
            "truncated": truncated,
            // What the rendering above destroys, said plainly. `content` is
            // built line by line, so a carriage return never reaches the
            // model and neither does a missing final newline — and a model
            // rewriting the file from what it saw would silently reformat
            // every line of a Windows-authored document. Telling it beats
            // guessing on its behalf: the tool that guessed could not tell
            // "the model dropped the CRs because we hid them" from "the
            // user asked for LF", so it broke the second case silently
            // (twenty-third round).
            "line_endings": line_endings(&text),
            "final_newline": text.is_empty() || text.ends_with('\n'),
            "content": body,
        });
        // The digest rides ONLY a read that showed the whole file. An
        // offset read reports `truncated: false` whenever nothing follows
        // its window, so the flag alone would call a read of the last 1500
        // lines a complete look and license a write that deletes the first
        // 1500 (nineteenth round). The condition here is the honest one:
        // started at line 1 and nothing left after.
        if offset == 1 && !truncated {
            result[DIGEST] = json!(crate::digest::of_bytes(text.as_bytes()));
        }
        Ok(result)
    }
}

/// How a file's lines are terminated, for `read_file` to report.
///
/// Counted over the WHOLE text, and "mixed" is a real answer: a file that
/// mixes both has no single convention, and calling it one or the other
/// is how a stray CRLF in a mostly-LF file ended up rewriting every line
/// of it (twenty-third round).
fn line_endings(text: &str) -> &'static str {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count() - crlf;
    match (crlf, lf) {
        (0, 0) => "none",
        (_, 0) => "crlf",
        (0, _) => "lf",
        _ => "mixed",
    }
}

/// A view of `text` with one line-ending convention, borrowed when it
/// already has it. Matching happens on this view so a quote composed from
/// what `read_file` rendered — which never shows a carriage return —
/// matches the file it came from.
fn flatten(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains("\r\n") {
        std::borrow::Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// Where each match of `flat_old` sits in the RAW text, given its
/// positions in the flattened view.
///
/// Flattening only DELETES bytes — a carriage return before a newline —
/// so the two texts run in step and one walk maps every position. This is
/// what makes the count and the replacement the same set: three rounds
/// searched one representation and edited another, and each time the gap
/// between them was a defect (a match counted and never found, a
/// replace_all that reported more than it did).
fn raw_ranges(raw: &str, flat_starts: &[usize], flat_old_len: usize) -> Vec<(usize, usize)> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(flat_starts.len());
    let mut want = flat_starts.iter().peekable();
    let mut open: Option<(usize, usize)> = None;
    let (mut i, mut f) = (0usize, 0usize);
    loop {
        if let Some((start, flat_end)) = open
            && f == flat_end
        {
            out.push((start, i));
            open = None;
        }
        if open.is_none()
            && let Some(&&flat_start) = want.peek()
            && f == flat_start
        {
            want.next();
            open = Some((i, flat_start + flat_old_len));
        }
        if i >= bytes.len() {
            break;
        }
        // The dropped carriage return: raw advances, flat does not.
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        i += 1;
        f += 1;
    }
    out
}

/// The line ending a replacement landing at `raw[start..end]` should use.
///
/// Whatever the replaced text itself used, if it spanned a line; otherwise
/// whatever the line it sits on uses. Taken from the bytes being replaced
/// rather than from the file as a whole, so a file that mixes conventions
/// keeps each region's own — and taken from somewhere at all, rather than
/// from a find-order tie-break, which put an LF break inside a Windows
/// paragraph (twenty-sixth round).
fn local_ending(raw: &str, start: usize, end: usize) -> &'static str {
    let replaced = &raw[start..end];
    if replaced.contains("\r\n") {
        return "\r\n";
    }
    if replaced.contains('\n') {
        return "\n";
    }
    if let Some(offset) = raw[end..].find('\n') {
        let at = end + offset;
        return if raw[..at].ends_with('\r') {
            "\r\n"
        } else {
            "\n"
        };
    }
    if let Some(at) = raw[..start].rfind('\n') {
        return if raw[..at].ends_with('\r') {
            "\r\n"
        } else {
            "\n"
        };
    }
    "\n"
}

/// Text written under one of the [`crate::tools::offer::FORMATS`] names
/// is a file no program opens, so the two text tools refuse the name and
/// say which tools do that work.
fn text_only(tool: &str, raw: &str) -> Result<(), ToolError> {
    let Some(format) = crate::tools::offer::format_of(raw) else {
        return Ok(());
    };
    use crate::tools::{pdf, slides, spreadsheet, word};
    let (create, edit) = match format {
        "docx" => (word::CREATE_DOCX, word::EDIT_DOCX),
        "xlsx" => (spreadsheet::CREATE_XLSX, spreadsheet::EDIT_XLSX),
        "pptx" => (slides::CREATE_PPTX, slides::EDIT_PPTX),
        "pdf" => (pdf::CREATE_PDF, pdf::EDIT_PDF),
        _ => return Ok(()),
    };
    Err(ToolError::Failed(format!(
        "{tool} writes plain text, which would leave {} a file no program can open. Use {create} or {edit} for it. If you do not have them, load the {format} skill with use_skill first: its tools arrive with your next step.",
        display_name(raw)
    )))
}

// --------------------------------------------------------------- write_file

pub struct WriteFile;

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &'static str {
        WRITE_FILE
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            // The read-before-overwrite requirement is stated HERE because
            // this is where the model looks. Enforcing it only in the
            // runtime made the ordinary "now shorten it" turn cost a
            // refusal round-trip and put an error row in front of the user
            // on the happy path (eighteenth round).
            description: "Create or overwrite a text file in a working folder. Parent directories are created as needed. The file is written exactly as you send it. If it already exists, read all of it first, and read it again if anything may have changed it since — the whole file is replaced by what you send, so anything you have not read is deleted — and match the line_endings and final_newline that read_file reported, unless the user asked you to change them.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute destination path inside a working folder"},
                    "content": {"type": "string"}
                }),
                &["path", "content"],
            ),
        }
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        opt_str(args, "path")
            .map(String::from)
            .into_iter()
            .collect()
    }
    fn mutation_targets(&self, args: &Value) -> Vec<String> {
        // The one path this tool takes is also the one it overwrites;
        // whether the file pre-exists is the backup store's question.
        self.arg_paths(args)
    }
    fn overwrites_whole_file(&self, args: &Value) -> Option<String> {
        opt_str(args, "path").map(str::to_string)
    }
    fn run_leaves_a_file(&self) -> bool {
        true
    }
    fn whole_file_content<'a>(&self, args: &'a Value) -> Option<&'a str> {
        args.get("content")?.as_str()
    }
    async fn check(&self, args: &Value, _ctx: &ToolCtx) -> Result<(), ToolError> {
        text_only(WRITE_FILE, opt_str(args, "path").unwrap_or_default())
    }
    fn summarize(&self, args: &Value) -> String {
        format!(
            "Write {}",
            opt_str(args, "path").map(display_name).unwrap_or("a file")
        )
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let raw = req_str(&args, "path")?;
        text_only(WRITE_FILE, raw)?;
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs("'content' (string) is required".into()))?;
        let path = ctx.guard.resolve(raw)?;

        let existing_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let existed = existing_len > 0 || path.exists();
        if existing_len >= TRUNCATE_GUARD_MIN_EXISTING && content.len() <= TRUNCATE_GUARD_MAX_NEW {
            return Err(ToolError::Failed(format!(
                "Refusing to overwrite {} ({existing_len} bytes) with near-empty content — that is an effective deletion. If the user wants it removed, use delete_path; otherwise write the full replacement content.",
                display_name(raw)
            )));
        }

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ToolError::Io(e.to_string()))?;
        }
        // Exactly the bytes the model composed. The twenty-second round
        // had this tool silently re-punctuate its output to match the file
        // it was replacing, to stop a Windows-authored document being
        // reformatted by an ordinary rewrite. That cure was worse: it made
        // "convert this file to Windows line endings" a silent no-op that
        // reported success, it broke the runtime's ability to recognise
        // this call's own output after a crash, and one stray CRLF in a
        // mostly-LF file converted the whole file the other way. The
        // information was destroyed at READ time, so that is where it is
        // restored — `read_file` now tells the model how the file is
        // punctuated, and the model decides (twenty-third round).
        std::fs::write(&path, content).map_err(|e| ToolError::Io(format!("{raw}: {e}")))?;
        Ok(json!({
            "path": path.to_string_lossy(),
            "action": if existed { "overwrote" } else { "created" },
            "bytes": content.len(),
            // What was actually put down, so a rewrite that re-punctuates
            // the user's file leaves a trace. Reported rather than
            // compared: computing "changed from what" meant reading the
            // whole old file back on every overwrite, which for a large
            // export is a needless second pass — `read_file` has already
            // told the model what was there, and these two facts are what
            // it said (twenty-fifth round). Both, because write_file's
            // description asks the model to preserve both.
            "line_endings": line_endings(content),
            "final_newline": content.is_empty() || content.ends_with('\n'),
            // A file the assistant wrote is one it has seen whole — this is
            // what stops the file the task CREATED being exempt from the
            // rule, and what stops its own writes tripping it.
            DIGEST: crate::digest::of_bytes(content.as_bytes()),
        }))
    }
}

// ---------------------------------------------------------------- edit_file

pub struct EditFile;

#[async_trait]
impl Tool for EditFile {
    fn name(&self) -> &'static str {
        "edit_file"
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Replace exact text in a file. old_text must match the file's text exactly and be unique unless replace_all is true; line breaks match whichever convention the file uses, so quote the text as read_file showed it. Only the text you name is touched, and the file keeps its own line endings — to CHANGE a file's line endings, use write_file, which writes exactly what you send. Prefer this over write_file for a targeted change.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string"},
                    "old_text": {"type": "string", "description": "Exact text to find"},
                    "new_text": {"type": "string", "description": "Replacement text"},
                    "replace_all": {"type": "boolean", "description": "Replace every occurrence (default false)"}
                }),
                &["path", "old_text", "new_text"],
            ),
        }
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        opt_str(args, "path")
            .map(String::from)
            .into_iter()
            .collect()
    }
    fn mutation_targets(&self, args: &Value) -> Vec<String> {
        self.arg_paths(args)
    }
    fn run_leaves_a_file(&self) -> bool {
        true
    }
    async fn check(&self, args: &Value, _ctx: &ToolCtx) -> Result<(), ToolError> {
        text_only(self.name(), opt_str(args, "path").unwrap_or_default())
    }
    fn summarize(&self, args: &Value) -> String {
        format!(
            "Edit {}",
            opt_str(args, "path").map(display_name).unwrap_or("a file")
        )
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let raw = req_str(&args, "path")?;
        text_only(self.name(), raw)?;
        let old_text = req_str(&args, "old_text")?;
        let new_text = args
            .get("new_text")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs("'new_text' (string) is required".into()))?;
        let replace_all = opt_bool(&args, "replace_all", false);

        let path = ctx.guard.resolve(raw)?;
        let text =
            std::fs::read_to_string(&path).map_err(|e| ToolError::Io(format!("{raw}: {e}")))?;

        // Matched against a view of the file with one line-ending
        // convention, and edited in the file's own.
        //
        // The model composes old_text from what `read_file` showed it, and
        // that rendering is line by line, so a multi-line quote carries
        // plain newlines even when the file on disk is CRLF. Requiring the
        // model to supply the carriage returns instead was tried and does
        // not work: driven against a real local model, it read the file,
        // noted "this file uses CRLF line endings" in its own plan,
        // inspected the raw bytes with `od -c`, and still sent plain
        // newlines three times running, leaving the file untouched
        // (2026-08-13, the live check that replaced the guess).
        //
        // What went wrong the three times BEFORE that was never the
        // flattening — it was searching one representation and editing
        // another. Here the search yields byte ranges in the raw text, so
        // the count and the replacement are the same set: a match that
        // straddles the two conventions is found, and `replacements` is
        // what was replaced.
        let flat_text = flatten(&text);
        let flat_old = flatten(old_text);
        let starts: Vec<usize> = flat_text
            .match_indices(flat_old.as_ref())
            .map(|(at, _)| at)
            .collect();
        if starts.is_empty() {
            return Err(ToolError::Failed(format!(
                "old_text not found in {} — re-read the file and match its current content exactly",
                display_name(raw)
            )));
        }
        if starts.len() > 1 && !replace_all {
            return Err(ToolError::Failed(format!(
                "old_text appears {} times in {} — include more surrounding context to make it unique, or set replace_all",
                starts.len(),
                display_name(raw)
            )));
        }
        let ranges = raw_ranges(&text, &starts, flat_old.len());
        let replacements = if replace_all { ranges.len() } else { 1 };

        // The replacement is punctuated to the line it lands on, so this
        // tool never changes a file's convention. Asking it to is
        // `write_file`'s job — that one writes exactly what it is given.
        let flat_new = flatten(new_text);
        let mut updated = String::with_capacity(text.len());
        let mut cut = 0usize;
        for &(start, end) in ranges.iter().take(replacements) {
            updated.push_str(&text[cut..start]);
            let eol = local_ending(&text, start, end);
            if eol == "\n" {
                updated.push_str(&flat_new);
            } else {
                updated.push_str(&flat_new.replace('\n', eol));
            }
            cut = end;
        }
        updated.push_str(&text[cut..]);
        // Same effective-deletion guard as write_file: an edit that empties a
        // substantial file is a deletion wearing a Write-tier costume.
        if text.len() as u64 >= TRUNCATE_GUARD_MIN_EXISTING
            && updated.trim().len() <= TRUNCATE_GUARD_MAX_NEW
        {
            return Err(ToolError::Failed(format!(
                "Refusing to empty {} ({} bytes) with an edit — that is an effective deletion. If the user wants it removed, use delete_path so it goes to the Trash; otherwise keep the content you are not changing.",
                display_name(raw),
                text.len()
            )));
        }
        std::fs::write(&path, &updated).map_err(|e| ToolError::Io(e.to_string()))?;
        Ok(json!({
            "path": path.to_string_lossy(),
            "replacements": replacements,
        }))
    }
}

// ----------------------------------------------------------------- list_dir

pub struct ListDir;

#[async_trait]
impl Tool for ListDir {
    fn name(&self) -> &'static str {
        "list_dir"
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Read
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "List one directory level: names, kinds (file/dir/symlink), sizes.".into(),
            parameters: schema(json!({"path": {"type": "string"}}), &["path"]),
        }
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        opt_str(args, "path")
            .map(String::from)
            .into_iter()
            .collect()
    }
    fn summarize(&self, args: &Value) -> String {
        format!(
            "List {}",
            opt_str(args, "path")
                .map(display_name)
                .unwrap_or("a folder")
        )
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let raw = req_str(&args, "path")?;
        let path = ctx.guard.resolve(raw)?;
        let mut entries = Vec::new();
        let rd = std::fs::read_dir(&path).map_err(|e| ToolError::Io(format!("{raw}: {e}")))?;
        for entry in rd {
            let entry = entry.map_err(|e| ToolError::Io(e.to_string()))?;
            let md = entry.metadata().map_err(|e| ToolError::Io(e.to_string()))?;
            let kind = if md.is_dir() {
                "dir"
            } else if md.file_type().is_symlink() {
                "symlink"
            } else {
                "file"
            };
            entries.push(json!({
                "name": entry.file_name().to_string_lossy(),
                "kind": kind,
                "size": if md.is_file() { Some(md.len()) } else { None },
            }));
        }
        entries.sort_by(|a, b| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .cmp(b["name"].as_str().unwrap_or(""))
        });
        Ok(json!({"path": path.to_string_lossy(), "entries": entries}))
    }
}

// --------------------------------------------------------------- glob_files

pub struct GlobFiles;

#[async_trait]
impl Tool for GlobFiles {
    fn name(&self) -> &'static str {
        "glob_files"
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Read
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Find files matching a glob pattern (e.g. **/*.xlsx) under a working folder, recursively.".into(),
            parameters: schema(
                json!({
                    "pattern": {"type": "string", "description": "Glob pattern relative to path"},
                    "path": {"type": "string", "description": "Folder to search under"}
                }),
                &["pattern", "path"],
            ),
        }
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        opt_str(args, "path")
            .map(String::from)
            .into_iter()
            .collect()
    }
    fn summarize(&self, args: &Value) -> String {
        format!(
            "Find files matching {}",
            opt_str(args, "pattern").unwrap_or("a pattern")
        )
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let pattern = req_str(&args, "pattern")?;
        let raw = req_str(&args, "path")?;
        let root = ctx.guard.resolve(raw)?;
        let glob = globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|e| ToolError::InvalidArgs(format!("bad glob: {e}")))?
            .compile_matcher();

        let mut matches = Vec::new();
        let mut truncated = false;
        for entry in walkdir::WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry.path().strip_prefix(&root).unwrap_or(entry.path());
            if glob.is_match(rel) {
                if matches.len() >= GLOB_MATCH_CAP {
                    truncated = true;
                    break;
                }
                matches.push(entry.path().to_string_lossy().into_owned());
            }
        }
        Ok(json!({"matches": matches, "truncated": truncated}))
    }
}

// ------------------------------------------------------------- search_files

pub struct SearchFiles;

#[async_trait]
impl Tool for SearchFiles {
    fn name(&self) -> &'static str {
        "search_files"
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Read
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Search file contents with a regular expression (plain text works too). Returns matching lines with file and line number.".into(),
            parameters: schema(
                json!({
                    "query": {"type": "string", "description": "Regex or plain text"},
                    "path": {"type": "string", "description": "Folder to search under"},
                    "glob": {"type": "string", "description": "Optional filename filter, e.g. *.md"},
                    "max_results": {"type": "integer", "description": "Default 50"}
                }),
                &["query", "path"],
            ),
        }
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        opt_str(args, "path")
            .map(String::from)
            .into_iter()
            .collect()
    }
    fn summarize(&self, args: &Value) -> String {
        format!(
            "Search for \"{}\"",
            opt_str(args, "query").unwrap_or("a pattern")
        )
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let query = req_str(&args, "query")?;
        let raw = req_str(&args, "path")?;
        let max_results = opt_u64(&args, "max_results").unwrap_or(50) as usize;
        let root = ctx.guard.resolve(raw)?;

        let re = regex::RegexBuilder::new(query)
            .build()
            .or_else(|_| regex::RegexBuilder::new(&regex::escape(query)).build())
            .map_err(|e| ToolError::InvalidArgs(format!("bad pattern: {e}")))?;

        let glob = match opt_str(&args, "glob") {
            Some(g) => Some(
                globset::GlobBuilder::new(g)
                    .build()
                    .map_err(|e| ToolError::InvalidArgs(format!("bad glob: {e}")))?
                    .compile_matcher(),
            ),
            None => None,
        };

        let mut matches = Vec::new();
        let mut truncated = false;
        'outer: for entry in walkdir::WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            if let Some(g) = &glob
                && !g.is_match(entry.file_name())
            {
                continue;
            }
            if entry.metadata().map(|m| m.len()).unwrap_or(u64::MAX) > SEARCH_FILE_CAP_BYTES {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue; // binary or unreadable — skip
            };
            for (i, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    if matches.len() >= max_results {
                        truncated = true;
                        break 'outer;
                    }
                    matches.push(json!({
                        "path": entry.path().to_string_lossy(),
                        "line": i + 1,
                        "text": line.trim_end(),
                    }));
                }
            }
        }
        Ok(json!({"matches": matches, "truncated": truncated}))
    }
}

// ---------------------------------------------------------------- move_path

pub struct MovePath;

#[async_trait]
impl Tool for MovePath {
    fn name(&self) -> &'static str {
        "move_path"
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    /// Replacing an existing destination displaces that file, so an
    /// overwriting move is gated as a deletion: always approved explicitly,
    /// never rememberable, shown as destructive.
    fn tier_for(&self, args: &Value) -> RiskTier {
        if opt_bool(args, "overwrite", false) {
            RiskTier::Delete
        } else {
            RiskTier::Write
        }
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Move or rename a file or folder inside the working folders. Set copy=true to copy instead. Refuses to overwrite an existing destination unless overwrite=true — and an overwriting move needs the user's approval, moving the replaced file to the Trash.".into(),
            parameters: schema(
                json!({
                    "source": {"type": "string"},
                    "destination": {"type": "string"},
                    "copy": {"type": "boolean", "description": "Copy instead of move (default false)"},
                    "overwrite": {"type": "boolean", "description": "Allow replacing an existing destination (default false)"}
                }),
                &["source", "destination"],
            ),
        }
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        ["source", "destination"]
            .iter()
            .filter_map(|k| opt_str(args, k).map(String::from))
            .collect()
    }
    fn mutation_targets(&self, args: &Value) -> Vec<String> {
        // Only an overwriting move destroys content — the destination's.
        // The source lives on wherever it lands.
        if opt_bool(args, "overwrite", false) {
            opt_str(args, "destination")
                .map(String::from)
                .into_iter()
                .collect()
        } else {
            Vec::new()
        }
    }
    fn file_changes(&self, args: &Value) -> Vec<FileChange> {
        let Some(destination) = opt_str(args, "destination") else {
            return Vec::new();
        };
        match opt_str(args, "source") {
            Some(source) if !opt_bool(args, "copy", false) => vec![FileChange::Moved {
                from: source.to_string(),
                to: destination.to_string(),
            }],
            _ => vec![FileChange::Written(destination.to_string())],
        }
    }
    /// The displaced destination is what an overwriting move sends to the
    /// Trash — the same path `mutation_targets` backs up — and only when
    /// something is there: a destination that does not exist yet is not
    /// replaced, and a card listing it as "not found" under "it moves to
    /// the Trash" read as a broken call (review of 2026-08-21). No reason:
    /// the tool has no such argument.
    fn trash_proposal(&self, args: &Value, guard: &PathGuard) -> Option<TrashProposal> {
        // Only "nothing there" drops the destination; a destination the
        // sandbox refuses stays, so the card can label it ("outside the
        // working folders") instead of showing a bare row for a call that
        // will fail.
        let paths: Vec<String> = self
            .mutation_targets(args)
            .into_iter()
            .filter(|dest| {
                !matches!(
                    guard.resolve_entry(dest),
                    Err(SandboxError::Unresolvable(_))
                )
            })
            .collect();
        (!paths.is_empty()).then_some(TrashProposal {
            paths,
            reason: None,
        })
    }
    fn run_leaves_a_file(&self) -> bool {
        true
    }
    fn summarize(&self, args: &Value) -> String {
        let verb = if opt_bool(args, "copy", false) {
            "Copy"
        } else {
            "Move"
        };
        let base = format!(
            "{verb} {} → {}",
            opt_str(args, "source").map(display_name).unwrap_or("?"),
            opt_str(args, "destination")
                .map(display_name)
                .unwrap_or("?"),
        );
        if opt_bool(args, "overwrite", false) {
            format!("{base}, replacing the existing file (it moves to the Trash)")
        } else {
            base
        }
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let source_raw = req_str(&args, "source")?;
        let dest_raw = req_str(&args, "destination")?;
        let copy = opt_bool(&args, "copy", false);
        let overwrite = opt_bool(&args, "overwrite", false);

        // Copying READS the source's content, so it must satisfy the same
        // rule as read_file: resolve() follows symlinks and refuses anything
        // whose target lands outside the grants. Moving only relinks the
        // entry itself, so resolve_entry (no-follow) is the right check —
        // using it for a copy would let a link smuggle outside bytes in.
        let source = if copy {
            ctx.guard.resolve(source_raw)?
        } else {
            ctx.guard.resolve_entry(source_raw)?
        };
        // The destination is replaced as an ENTRY: a link there is what
        // the move displaces, never its target — POSIX rename semantics,
        // and what the card says. resolve_entry needs the entry to exist;
        // a fresh name resolves as a path to create. (Review of
        // 2026-08-21: resolving through the link trashed the TARGET while
        // the card promised the link would move.)
        let dest = match ctx.guard.resolve_entry(dest_raw) {
            Ok(existing) => existing,
            Err(SandboxError::Unresolvable(_)) => ctx.guard.resolve(dest_raw)?,
            Err(e) => return Err(e.into()),
        };
        // The same entry under both names (also `/g/a` and `/g/./a`) is
        // nothing to do — and with overwrite it would trash the file and
        // then fail to find it (review of 2026-08-21).
        if source == dest {
            return Err(ToolError::Failed(format!(
                "{} is already at that path — source and destination are the same entry",
                display_name(source_raw)
            )));
        }
        // symlink_metadata, not exists(): a dangling link at the
        // destination is still an entry the move would replace.
        let dest_exists = std::fs::symlink_metadata(&dest).is_ok();
        if dest_exists && !overwrite {
            return Err(ToolError::Failed(format!(
                "{} already exists — set overwrite=true to replace it",
                display_name(dest_raw)
            )));
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ToolError::Io(e.to_string()))?;
        }

        // Replacing an existing destination destroys its contents. Route the
        // old file to the Trash first so the engine keeps its promise that
        // nothing it does is unrecoverable.
        let replaced = if dest_exists {
            ctx.trasher.trash(&dest).map_err(|e| {
                ToolError::Failed(format!(
                    "could not move the existing {} to the Trash: {e}",
                    display_name(dest_raw)
                ))
            })?;
            true
        } else {
            false
        };

        if copy {
            let md =
                std::fs::symlink_metadata(&source).map_err(|e| ToolError::Io(e.to_string()))?;
            if md.is_dir() {
                copy_dir(&source, &dest)?;
            } else {
                std::fs::copy(&source, &dest).map_err(|e| ToolError::Io(e.to_string()))?;
            }
        } else {
            std::fs::rename(&source, &dest).map_err(|e| ToolError::Io(e.to_string()))?;
        }
        Ok(json!({
            "action": if copy { "copied" } else { "moved" },
            "source": source.to_string_lossy(),
            "destination": dest.to_string_lossy(),
            "replaced_existing": replaced,
            "note": if replaced {
                Some("The file that was at the destination was moved to the Trash and can be restored.")
            } else {
                None
            },
        }))
    }
}

fn copy_dir(src: &std::path::Path, dst: &std::path::Path) -> Result<(), ToolError> {
    // Copying a directory into itself makes the walk consume its own output.
    if dst.starts_with(src) {
        return Err(ToolError::Failed(format!(
            "cannot copy {} into itself ({})",
            src.display(),
            dst.display()
        )));
    }
    std::fs::create_dir_all(dst).map_err(|e| ToolError::Io(e.to_string()))?;
    for entry in walkdir::WalkDir::new(src)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        let rel = entry.path().strip_prefix(src).unwrap_or(entry.path());
        if rel.as_os_str().is_empty() {
            continue;
        }
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| ToolError::Io(e.to_string()))?;
        } else if entry.file_type().is_file() {
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p).map_err(|e| ToolError::Io(e.to_string()))?;
            }
            std::fs::copy(entry.path(), &target).map_err(|e| ToolError::Io(e.to_string()))?;
        }
        // Symlinks inside a copied tree are intentionally skipped: copying a
        // link could smuggle an outside reference into the destination.
    }
    Ok(())
}

// -------------------------------------------------------------- delete_path

pub struct DeletePath;

#[async_trait]
impl Tool for DeletePath {
    fn name(&self) -> &'static str {
        "delete_path"
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Delete
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Move files or folders to the Trash (recoverable — nothing is permanently deleted). Always requires the user's approval.".into(),
            parameters: schema(
                json!({
                    "paths": {"type": "array", "items": {"type": "string"}, "description": "Absolute paths to trash"},
                    "reason": {"type": "string", "description": "One line shown to the user explaining why"}
                }),
                &["paths"],
            ),
        }
    }
    fn file_changes(&self, args: &Value) -> Vec<FileChange> {
        self.arg_paths(args)
            .into_iter()
            .map(FileChange::Removed)
            .collect()
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        // The same path named twice is one entry — for the title as much
        // as for the gate and the list.
        let mut out: Vec<String> = Vec::new();
        for p in args
            .get("paths")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !out.iter().any(|q| q == p) {
                out.push(p.to_string());
            }
        }
        out
    }
    fn trash_proposal(&self, args: &Value, _guard: &PathGuard) -> Option<TrashProposal> {
        let paths = self.arg_paths(args);
        // Nothing proposed (malformed arguments) is nothing to itemise:
        // the card keeps its plain path list instead of showing an empty
        // one, and execute refuses the call.
        (!paths.is_empty()).then(|| TrashProposal {
            paths,
            reason: opt_str(args, "reason")
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(String::from),
        })
    }
    fn summarize(&self, args: &Value) -> String {
        let paths = self.arg_paths(args);
        match paths.len() {
            0 => "Move items to Trash".into(),
            1 => format!("Move {} to Trash", display_name(&paths[0])),
            n => format!("Move {n} items to Trash"),
        }
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let raws = self.arg_paths(&args);
        if raws.is_empty() {
            return Err(ToolError::InvalidArgs(
                "'paths' (non-empty array) is required".into(),
            ));
        }
        // One plan, shared with the card (see trash::plan): repeats and
        // entries inside a proposed folder fold away, and anything the
        // sandbox cannot resolve refuses the whole batch before anything
        // moves, rather than partially trashing.
        let plan = trash::plan(&ctx.guard, &raws);
        let mut entries: Vec<std::path::PathBuf> = Vec::with_capacity(plan.planned.len());
        for p in plan.planned {
            match p {
                trash::Planned::Entry { path, .. } => entries.push(path),
                trash::Planned::Unresolved { error, .. } => return Err(error.into()),
                trash::Planned::Folded { .. } => {}
            }
        }
        let mut trashed: Vec<String> = Vec::new();
        for p in &entries {
            if let Err(e) = ctx.trasher.trash(p) {
                // Honest about a half-done batch. What is already in the
                // Trash stays there (it is recoverable), and the model has
                // to know which entries those are: a retry of the whole
                // batch would find them missing and refuse everything.
                let done = if trashed.is_empty() {
                    String::new()
                } else {
                    format!(
                        " Already moved to the Trash before the failure (do not retry these): {}.",
                        trashed.join(", ")
                    )
                };
                return Err(ToolError::Failed(format!(
                    "could not trash {}: {e}.{done}",
                    p.display()
                )));
            }
            trashed.push(p.to_string_lossy().into_owned());
        }
        let mut out = json!({"trashed": trashed, "note": "Items were moved to the Trash and can be restored."});
        if !plan.folded.is_empty() {
            // Named again, or inside a folder that moved: in the Trash
            // with it — not a failure, not something to retry.
            out["folded"] = json!(plan.folded);
            out["note"] = json!(
                "Items were moved to the Trash and can be restored. Paths under `folded` named an entry already listed, or one inside a folder that moved: they went with it."
            );
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::testutil::MockTrasher;
    use crate::sandbox::{PathGuard, SandboxError, Trasher};
    use std::sync::Arc;
    use tempfile::TempDir;

    struct Fx {
        grant: TempDir,
        _graveyard: TempDir,
        _backups: TempDir,
        ctx: ToolCtx,
    }

    fn fx() -> Fx {
        let grant = TempDir::new().unwrap();
        let graveyard = TempDir::new().unwrap();
        let backups = TempDir::new().unwrap();
        let ctx = ToolCtx {
            guard: PathGuard::new([grant.path().to_path_buf()]).unwrap(),
            trasher: Arc::new(MockTrasher::new(graveyard.path().to_path_buf())),
            backup: Arc::new(crate::sandbox::backup::BackupStore::new(
                backups.path().to_path_buf(),
                vec![grant.path().to_path_buf()],
            )),
            tmp_dir: backups.path().join("tmp"),
            pdf: Arc::new(crate::office::pdf::NoPdf),
        };
        Fx {
            grant,
            _graveyard: graveyard,
            _backups: backups,
            ctx,
        }
    }

    fn p(fx: &Fx, rel: &str) -> String {
        fx.grant.path().join(rel).to_string_lossy().into_owned()
    }

    async fn run(tool: &dyn Tool, fx: &Fx, args: serde_json::Value) -> Result<Value, ToolError> {
        tool.execute(args, &fx.ctx, &crate::tools::ExecOpts::default())
            .await
    }

    /// Reviewer reproduction (2026-08-13, twentieth round): both numbers
    /// come from the model. `offset - 1 + limit` panicked in debug and
    /// wrapped to 0 in release, and a wrapped 0 reported every non-empty
    /// file as truncated — which suppresses the digest on every read and
    /// so refuses every whole-file write for the rest of the session.
    #[tokio::test]
    async fn an_absurd_limit_neither_panics_nor_wraps() {
        let f = fx();
        std::fs::write(f.grant.path().join("a.md"), "one\ntwo\n").unwrap();
        let out = run(
            &ReadFile,
            &f,
            json!({"path": p(&f, "a.md"), "offset": 2, "limit": u64::MAX}),
        )
        .await
        .unwrap();
        assert_eq!(out["truncated"], json!(false));
        // A read from an offset never vouches for the whole file, however
        // much of it the limit would have allowed.
        assert!(out.get(DIGEST).is_none());
    }

    /// Reviewer reproduction (2026-08-13, twenty-third round): the model
    /// cannot preserve what it was never shown. `content` is rendered line
    /// by line, so `read_file` says outright how the file is punctuated.
    /// The round before had `write_file` silently re-punctuate its output
    /// instead, which made "convert this file to Windows line endings" a
    /// no-op that reported success.
    #[tokio::test]
    async fn a_read_says_how_the_file_is_punctuated() {
        let f = fx();
        std::fs::write(f.grant.path().join("crlf.md"), "one\r\ntwo\r\n").unwrap();
        std::fs::write(f.grant.path().join("lf.md"), "one\ntwo\n").unwrap();
        std::fs::write(f.grant.path().join("mixed.md"), "one\r\ntwo\n").unwrap();
        std::fs::write(f.grant.path().join("bare.txt"), "no newline").unwrap();

        for (name, endings, final_newline) in [
            ("crlf.md", "crlf", true),
            ("lf.md", "lf", true),
            // A file with both has no convention to preserve, and saying
            // it has one is how a stray CRLF rewrote a whole LF file.
            ("mixed.md", "mixed", true),
            ("bare.txt", "none", false),
        ] {
            let out = run(&ReadFile, &f, json!({"path": p(&f, name)}))
                .await
                .unwrap();
            assert_eq!(out["line_endings"], json!(endings), "{name}");
            assert_eq!(out["final_newline"], json!(final_newline), "{name}");
            assert!(
                !out["content"].as_str().unwrap().contains('\r'),
                "{name}: the rendering still hides them, which is why it must say"
            );
        }
    }

    /// And the write puts down exactly what it was handed, so a request to
    /// change a file's punctuation can be carried out at all.
    #[tokio::test]
    async fn a_write_puts_down_exactly_what_it_was_given() {
        let f = fx();
        let file = f.grant.path().join("notes.txt");
        std::fs::write(&file, "one\ntwo\n").unwrap();
        let out = run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "notes.txt"), "content": "one\r\ntwo\r\n"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "one\r\ntwo\r\n",
            "\"convert this to Windows line endings\" has to be possible"
        );
        // And the digest names the bytes on disk, so the runtime can still
        // recognise this call's own output after a crash.
        assert_eq!(out[DIGEST], json!(crate::digest::of_file(&file).unwrap()));
    }

    /// A rewrite says what it put down, so a change to the file's
    /// punctuation leaves a trace in the transcript. The tool writes what
    /// it was given — the round before that had it silently re-punctuate,
    /// which made an explicit conversion a no-op — and the round after
    /// that read the whole old file back to say what changed, which is a
    /// second full pass over a file that `read_file` has already described
    /// (twenty-fifth round).
    #[tokio::test]
    async fn a_rewrite_says_what_it_put_down() {
        let f = fx();
        std::fs::write(f.grant.path().join("report.md"), "one\r\ntwo\r\n").unwrap();
        let out = run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "report.md"), "content": "one\ntwo revised"}),
        )
        .await
        .unwrap();
        assert_eq!(out["line_endings"], json!("lf"));
        assert_eq!(out["final_newline"], json!(false));
    }

    /// The live failure, now the contract. Driven against a real local
    /// model on 2026-08-13, requiring the model to supply the carriage
    /// returns itself did not work: it read the file, noted "this file
    /// uses CRLF line endings" in its own plan, checked the raw bytes with
    /// `od -c`, and still sent plain newlines three times running. The
    /// quote is matched as `read_file` rendered it, and the file keeps its
    /// punctuation.
    #[tokio::test]
    async fn a_multi_line_quote_matches_a_windows_file() {
        let f = fx();
        let file = f.grant.path().join("report.md");
        let before = "# Report\r\n\r\nFirst paragraph line one.\r\nFirst paragraph line two.\r\n\r\nEnd.\r\n";
        std::fs::write(&file, before).unwrap();
        let out = run(
            &EditFile,
            &f,
            json!({
                "path": p(&f, "report.md"),
                "old_text": "First paragraph line one.\nFirst paragraph line two.",
                "new_text": "Revised line one.\nRevised line two.",
            }),
        )
        .await
        .unwrap();
        assert_eq!(out["replacements"], json!(1));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "# Report\r\n\r\nRevised line one.\r\nRevised line two.\r\n\r\nEnd.\r\n",
            "the replacement takes the punctuation of what it replaced"
        );
    }

    /// A single-line quote needs nothing special either way.
    #[tokio::test]
    async fn a_single_line_edit_needs_nothing_special() {
        let f = fx();
        let file = f.grant.path().join("report.md");
        std::fs::write(&file, "intro\r\nold\r\nend\r\n").unwrap();
        run(
            &EditFile,
            &f,
            json!({"path": p(&f, "report.md"), "old_text": "old", "new_text": "new"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "intro\r\nnew\r\nend\r\n"
        );
    }

    /// This tool never changes a file's convention — the replacement is
    /// punctuated to the line it lands on, whichever way the model spelled
    /// it. Changing a file's line endings is `write_file`'s job, and that
    /// one writes exactly what it is given.
    #[tokio::test]
    async fn an_edit_keeps_the_files_own_line_endings() {
        let f = fx();
        let file = f.grant.path().join("notes.md");
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        run(
            &EditFile,
            &f,
            json!({
                "path": p(&f, "notes.md"),
                "old_text": "two\nthree",
                "new_text": "two\r\nthree",
            }),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\nthree\n");

        // The same request through write_file does change it.
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "notes.md"), "content": "one\r\ntwo\r\nthree\r\n"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "one\r\ntwo\r\nthree\r\n"
        );
    }

    /// Reviewer reproductions (2026-08-13, twenty-sixth round), now
    /// succeeding rather than erroring. Both used to report success for
    /// work that did not happen; the deletion turned them into refusals;
    /// mapping the match back to raw byte ranges makes them ordinary
    /// edits, because the search and the replacement are one set.
    #[tokio::test]
    async fn the_mixed_file_reproductions_are_edited_correctly() {
        let f = fx();

        // A quote whose line breaks straddle the two conventions.
        std::fs::write(
            f.grant.path().join("straddle.md"),
            "head\r\nA\r\nB\nC\r\ntail\n",
        )
        .unwrap();
        let out = run(
            &EditFile,
            &f,
            json!({"path": p(&f, "straddle.md"), "old_text": "A\nB\nC", "new_text": "Q"}),
        )
        .await
        .unwrap();
        assert_eq!(out["replacements"], json!(1));
        assert_eq!(
            std::fs::read_to_string(f.grant.path().join("straddle.md")).unwrap(),
            "head\r\nQ\r\ntail\n",
            "found, replaced, and everything around it left alone"
        );

        // replace_all over the same shape: what is counted is what is
        // replaced, and the FIRST occurrence is not skipped.
        std::fs::write(
            f.grant.path().join("partial.md"),
            "A\r\nB\nC\r\nsep\r\nA\r\nB\r\nC\r\ntail\n",
        )
        .unwrap();
        let out = run(
            &EditFile,
            &f,
            json!({
                "path": p(&f, "partial.md"),
                "old_text": "A\nB\nC",
                "new_text": "Q",
                "replace_all": true,
            }),
        )
        .await
        .unwrap();
        assert_eq!(out["replacements"], json!(2));
        assert_eq!(
            std::fs::read_to_string(f.grant.path().join("partial.md")).unwrap(),
            "Q\r\nsep\r\nQ\r\ntail\n"
        );
    }

    /// An inserted line takes the punctuation of the line it lands on, not
    /// of the file as a whole — so a Windows paragraph inside a mixed file
    /// does not acquire a stray Unix break (twenty-sixth round).
    #[tokio::test]
    async fn an_inserted_line_takes_the_local_convention() {
        let f = fx();
        let file = f.grant.path().join("mixed.md");
        std::fs::write(&file, "- item one\r\n- item three\r\nnotes\nend\n").unwrap();
        run(
            &EditFile,
            &f,
            json!({
                "path": p(&f, "mixed.md"),
                "old_text": "- item one",
                "new_text": "- item one\n- item two",
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "- item one\r\n- item two\r\n- item three\r\nnotes\nend\n"
        );
    }

    /// Uniqueness is a promise about the FILE: a block written once in
    /// each convention is two occurrences, not one.
    #[tokio::test]
    async fn an_edit_counts_matches_once_for_the_whole_file() {
        let f = fx();
        std::fs::write(
            f.grant.path().join("report.md"),
            "a\r\nb\r\nmiddle\r\na\nb\n",
        )
        .unwrap();
        let err = run(
            &EditFile,
            &f,
            json!({"path": p(&f, "report.md"), "old_text": "a\nb", "new_text": "x"}),
        )
        .await
        .expect_err("one occurrence in each convention is two occurrences");
        assert!(err.to_string().contains("appears 2 times"), "{err}");
    }

    /// A quote that genuinely is not there still fails, and says so
    /// without inventing a line-ending explanation for it.
    #[tokio::test]
    async fn a_quote_that_is_not_there_still_fails() {
        let f = fx();
        std::fs::write(f.grant.path().join("lf.md"), "one\ntwo\n").unwrap();
        let err = run(
            &EditFile,
            &f,
            json!({"path": p(&f, "lf.md"), "old_text": "three\nfour", "new_text": "x"}),
        )
        .await
        .expect_err("not in the file at all");
        assert!(err.to_string().contains("not found"), "{err}");
        assert!(!err.to_string().contains("line endings"), "{err}");
    }

    /// A complete read carries the digest; a partial one does not. This is
    /// the whole of what the read-before-overwrite rule reads.
    #[tokio::test]
    async fn only_a_complete_read_carries_a_digest() {
        let f = fx();
        let body = "one\ntwo\nthree\n";
        std::fs::write(f.grant.path().join("a.md"), body).unwrap();

        let whole = run(&ReadFile, &f, json!({"path": p(&f, "a.md")}))
            .await
            .unwrap();
        assert_eq!(
            whole[DIGEST],
            json!(crate::digest::of_bytes(body.as_bytes())),
            "a read from line 1 with nothing after it vouches for the file"
        );

        for partial in [
            json!({"path": p(&f, "a.md"), "limit": 1}),
            json!({"path": p(&f, "a.md"), "offset": 2}),
        ] {
            let out = run(&ReadFile, &f, partial.clone()).await.unwrap();
            assert!(
                out.get(DIGEST).is_none(),
                "a partial look must vouch for nothing: {partial}"
            );
        }
    }

    /// An edit deliberately records NO digest: a successful edit proves the
    /// model knew one unique substring, not the whole file, so a digest
    /// here would let a blind edit license a wholesale write.
    #[tokio::test]
    async fn an_edit_vouches_for_nothing() {
        let f = fx();
        std::fs::write(f.grant.path().join("a.md"), "one\ntwo\n").unwrap();
        let out = run(
            &EditFile,
            &f,
            json!({"path": p(&f, "a.md"), "old_text": "one", "new_text": "uno"}),
        )
        .await
        .unwrap();
        assert!(out.get(DIGEST).is_none());
        assert!(
            !DIGEST_RECORDING_TOOLS.contains(&EditFile.name()),
            "and it is not one of the tools the rule reads"
        );
    }

    #[tokio::test]
    async fn write_then_read_round_trip() {
        let f = fx();
        let out = run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "notes/a.md"), "content": "one\ntwo\nthree"}),
        )
        .await
        .unwrap();
        assert_eq!(out["action"], "created");

        let out = run(&ReadFile, &f, json!({"path": p(&f, "notes/a.md")}))
            .await
            .unwrap();
        assert_eq!(out["total_lines"], 3);
        assert!(out["content"].as_str().unwrap().contains("     2\ttwo"));

        // offset/limit window
        let out = run(
            &ReadFile,
            &f,
            json!({"path": p(&f, "notes/a.md"), "offset": 2, "limit": 1}),
        )
        .await
        .unwrap();
        let content = out["content"].as_str().unwrap();
        assert!(content.contains("two") && !content.contains("one") && !content.contains("three"));
        assert_eq!(out["truncated"], true);
    }

    #[tokio::test]
    async fn write_reports_overwrote_and_truncation_guard_fires() {
        let f = fx();
        let big = "x".repeat(5000);
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "big.txt"), "content": big}),
        )
        .await
        .unwrap();
        let out = run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "big.txt"), "content": "y".repeat(5000)}),
        )
        .await
        .unwrap();
        assert_eq!(out["action"], "overwrote");

        let err = run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "big.txt"), "content": ""}),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ToolError::Failed(_)));
        assert!(err.to_string().contains("delete_path"));
    }

    #[tokio::test]
    async fn edit_file_uniqueness_rules() {
        let f = fx();
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "e.txt"), "content": "aaa bbb aaa"}),
        )
        .await
        .unwrap();

        let err = run(
            &EditFile,
            &f,
            json!({"path": p(&f, "e.txt"), "old_text": "zzz", "new_text": "q"}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not found"));

        let err = run(
            &EditFile,
            &f,
            json!({"path": p(&f, "e.txt"), "old_text": "aaa", "new_text": "q"}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("2 times"));

        let out = run(
            &EditFile,
            &f,
            json!({"path": p(&f, "e.txt"), "old_text": "aaa", "new_text": "q", "replace_all": true}),
        )
        .await
        .unwrap();
        assert_eq!(out["replacements"], 2);
        let out = run(&ReadFile, &f, json!({"path": p(&f, "e.txt")}))
            .await
            .unwrap();
        assert!(out["content"].as_str().unwrap().contains("q bbb q"));
    }

    #[tokio::test]
    async fn list_glob_and_search() {
        let f = fx();
        for (path, content) in [
            ("docs/r1.md", "quarterly revenue rose"),
            ("docs/r2.md", "headcount stayed flat"),
            ("docs/deep/r3.txt", "revenue dipped in march"),
            ("top.txt", "nothing here"),
        ] {
            run(
                &WriteFile,
                &f,
                json!({"path": p(&f, path), "content": content}),
            )
            .await
            .unwrap();
        }

        let out = run(&ListDir, &f, json!({"path": p(&f, "docs")}))
            .await
            .unwrap();
        let names: Vec<&str> = out["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["deep", "r1.md", "r2.md"]);

        let out = run(
            &GlobFiles,
            &f,
            json!({"pattern": "**/*.md", "path": p(&f, "")}),
        )
        .await
        .unwrap();
        assert_eq!(out["matches"].as_array().unwrap().len(), 2);

        let out = run(
            &SearchFiles,
            &f,
            json!({"query": "revenue", "path": p(&f, "")}),
        )
        .await
        .unwrap();
        assert_eq!(out["matches"].as_array().unwrap().len(), 2);

        let out = run(
            &SearchFiles,
            &f,
            json!({"query": "revenue", "path": p(&f, ""), "glob": "*.md"}),
        )
        .await
        .unwrap();
        assert_eq!(out["matches"].as_array().unwrap().len(), 1);

        let out = run(
            &SearchFiles,
            &f,
            json!({"query": "revenue", "path": p(&f, ""), "max_results": 1}),
        )
        .await
        .unwrap();
        assert_eq!(out["truncated"], true);

        // A plain-text query with regex metacharacters must not error.
        let out = run(
            &SearchFiles,
            &f,
            json!({"query": "rose (", "path": p(&f, "")}),
        )
        .await
        .unwrap();
        assert_eq!(out["matches"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn move_rename_copy_and_overwrite_refusal() {
        let f = fx();
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "a.txt"), "content": "A"}),
        )
        .await
        .unwrap();
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "b.txt"), "content": "B"}),
        )
        .await
        .unwrap();

        let err = run(
            &MovePath,
            &f,
            json!({"source": p(&f, "a.txt"), "destination": p(&f, "b.txt")}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("already exists"));

        let out = run(
            &MovePath,
            &f,
            json!({"source": p(&f, "a.txt"), "destination": p(&f, "sub/a2.txt")}),
        )
        .await
        .unwrap();
        assert_eq!(out["action"], "moved");
        assert!(!f.grant.path().join("a.txt").exists());
        assert!(f.grant.path().join("sub/a2.txt").exists());

        let out = run(
            &MovePath,
            &f,
            json!({"source": p(&f, "sub"), "destination": p(&f, "sub-copy"), "copy": true}),
        )
        .await
        .unwrap();
        assert_eq!(out["action"], "copied");
        assert!(f.grant.path().join("sub/a2.txt").exists());
        assert!(f.grant.path().join("sub-copy/a2.txt").exists());
    }

    #[tokio::test]
    async fn delete_routes_to_trash_and_batches_atomically() {
        let f = fx();
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "x.txt"), "content": "x"}),
        )
        .await
        .unwrap();
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "y.txt"), "content": "y"}),
        )
        .await
        .unwrap();

        // A batch containing an out-of-grant path is refused entirely.
        let err = run(
            &DeletePath,
            &f,
            json!({"paths": [p(&f, "x.txt"), "/etc/hosts"]}),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ToolError::Sandbox(SandboxError::OutsideGrants)
        ));
        assert!(
            f.grant.path().join("x.txt").exists(),
            "nothing trashed on refusal"
        );

        let out = run(
            &DeletePath,
            &f,
            json!({"paths": [p(&f, "x.txt"), p(&f, "y.txt")]}),
        )
        .await
        .unwrap();
        assert_eq!(out["trashed"].as_array().unwrap().len(), 2);
        assert!(!f.grant.path().join("x.txt").exists());
        assert!(!f.grant.path().join("y.txt").exists());
    }

    /// The same entry named twice is one deletion: a repeat must not fail
    /// the batch on its second pass over an entry the first pass moved.
    #[tokio::test]
    async fn delete_names_each_entry_once_even_when_the_model_repeats_it() {
        let f = fx();
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "x.txt"), "content": "x"}),
        )
        .await
        .unwrap();
        let variant = f
            .grant
            .path()
            .join(".")
            .join("x.txt")
            .to_string_lossy()
            .into_owned();
        let out = run(
            &DeletePath,
            &f,
            json!({"paths": [p(&f, "x.txt"), p(&f, "x.txt"), variant]}),
        )
        .await
        .unwrap();
        assert_eq!(out["trashed"].as_array().unwrap().len(), 1, "{out}");
        // The verbatim repeat never reaches the plan (arg_paths folds it,
        // so title, list and tool all count one); the textual variant is
        // folded by the plan and reported.
        assert_eq!(out["folded"].as_array().unwrap().len(), 1, "{out}");
        assert!(!f.grant.path().join("x.txt").exists());
        // The title counts the same way.
        assert_eq!(
            DeletePath.summarize(&json!({"paths": [p(&f, "x.txt"), p(&f, "x.txt")]})),
            "Move x.txt to Trash"
        );
    }

    /// Reviewer reproduction (2026-08-21): a batch naming a folder and an
    /// entry inside it trashed the folder, then failed on the vanished
    /// child and reported a half-done batch — although everything the
    /// user approved was already in the Trash.
    #[tokio::test]
    async fn delete_folds_an_entry_inside_a_folder_of_the_same_batch() {
        let f = fx();
        let drafts = f.grant.path().join("drafts");
        std::fs::create_dir(&drafts).unwrap();
        std::fs::write(drafts.join("old.md"), "old").unwrap();
        let out = run(
            &DeletePath,
            &f,
            json!({"paths": [p(&f, "drafts"), p(&f, "drafts/old.md")]}),
        )
        .await
        .unwrap();
        assert_eq!(out["trashed"].as_array().unwrap().len(), 1, "{out}");
        assert_eq!(out["folded"], json!([p(&f, "drafts/old.md")]), "{out}");
        assert!(
            out["note"].as_str().unwrap().contains("went with it"),
            "{out}"
        );
        assert!(!drafts.exists());
        assert!(
            f._graveyard.path().join("drafts").join("old.md").exists(),
            "the child is in the Trash inside its folder"
        );
    }

    /// Nothing proposed is nothing to itemise: a malformed delete call and
    /// an overwriting move onto a destination that is not there both get
    /// no Trash list (the card keeps its plain path list).
    #[tokio::test]
    async fn trash_proposals_are_none_when_nothing_would_move() {
        let f = fx();
        assert!(
            DeletePath
                .trash_proposal(&json!({"path": p(&f, "x.txt")}), &f.ctx.guard)
                .is_none()
        );
        assert!(
            DeletePath
                .trash_proposal(&json!({"paths": []}), &f.ctx.guard)
                .is_none()
        );
        let onto_new =
            json!({"source": p(&f, "a.md"), "destination": p(&f, "new.md"), "overwrite": true});
        assert!(MovePath.trash_proposal(&onto_new, &f.ctx.guard).is_none());
        std::fs::write(f.grant.path().join("new.md"), "there").unwrap();
        assert_eq!(
            MovePath
                .trash_proposal(&onto_new, &f.ctx.guard)
                .unwrap()
                .paths,
            vec![p(&f, "new.md")]
        );
    }

    /// Reviewer reproduction (2026-08-21): an overwriting move of a file
    /// onto itself trashed it and then failed to find it.
    #[tokio::test]
    async fn moving_an_entry_onto_itself_is_refused_before_anything_moves() {
        let f = fx();
        std::fs::write(f.grant.path().join("a.md"), "keep").unwrap();
        let variant = f
            .grant
            .path()
            .join(".")
            .join("a.md")
            .to_string_lossy()
            .into_owned();
        let err = run(
            &MovePath,
            &f,
            json!({"source": p(&f, "a.md"), "destination": variant, "overwrite": true}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("same entry"), "{err}");
        assert_eq!(
            std::fs::read_to_string(f.grant.path().join("a.md")).unwrap(),
            "keep"
        );
        assert!(
            std::fs::read_dir(f._graveyard.path())
                .unwrap()
                .next()
                .is_none(),
            "nothing reached the Trash"
        );
    }

    /// A destination the sandbox refuses is still itemised, so the card
    /// labels it instead of showing a bare row for a call that will fail.
    #[tokio::test]
    async fn an_overwriting_move_onto_an_outside_file_keeps_its_label() {
        let f = fx();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("b.md"), "b").unwrap();
        let dest = outside.path().join("b.md").to_string_lossy().into_owned();
        let args = json!({"source": p(&f, "a.md"), "destination": dest, "overwrite": true});
        let proposal = MovePath
            .trash_proposal(&args, &f.ctx.guard)
            .expect("a refused destination is still proposed, for its label");
        let d = crate::tools::trash::describe(&f.ctx.guard, proposal);
        assert_eq!(d.items[0].kind, crate::tools::trash::TrashItemKind::Outside);
    }

    /// Reviewer reproduction (2026-08-21): the card said "the link moves,
    /// what it points to stays" while execute resolved the destination
    /// through the link and trashed the TARGET. The destination is an
    /// entry: the link is displaced, its target untouched.
    #[tokio::test]
    async fn overwriting_move_onto_a_symlink_replaces_the_link_not_its_target() {
        use std::os::unix::fs::symlink;
        let f = fx();
        std::fs::write(f.grant.path().join("target.txt"), "TARGET").unwrap();
        std::fs::write(f.grant.path().join("src.txt"), "SOURCE").unwrap();
        symlink(
            f.grant.path().join("target.txt"),
            f.grant.path().join("link.txt"),
        )
        .unwrap();
        let args = json!({"source": p(&f, "src.txt"), "destination": p(&f, "link.txt"), "overwrite": true});
        let detail = crate::tools::trash::describe(
            &f.ctx.guard,
            MovePath.trash_proposal(&args, &f.ctx.guard).unwrap(),
        );
        assert_eq!(
            detail.items[0].kind,
            crate::tools::trash::TrashItemKind::Link
        );

        let out = run(&MovePath, &f, args).await.unwrap();
        assert_eq!(out["replaced_existing"], json!(true), "{out}");
        assert_eq!(
            std::fs::read_to_string(f.grant.path().join("target.txt")).unwrap(),
            "TARGET",
            "the link's target is untouched"
        );
        let md = std::fs::symlink_metadata(f.grant.path().join("link.txt")).unwrap();
        assert!(
            !md.file_type().is_symlink(),
            "the link's path now holds the moved file"
        );
        assert_eq!(
            std::fs::read_to_string(f.grant.path().join("link.txt")).unwrap(),
            "SOURCE"
        );
        let trashed_link = f._graveyard.path().join("link.txt");
        assert!(
            std::fs::symlink_metadata(&trashed_link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "what went to the Trash is the link itself"
        );
    }

    /// A trasher that refuses one name: the Trash move failing part-way
    /// through a batch (a volume with no Trash, a permission error).
    struct RefusesOne {
        inner: MockTrasher,
        name: &'static str,
    }

    impl Trasher for RefusesOne {
        fn trash(&self, path: &std::path::Path) -> Result<(), String> {
            if path.file_name() == Some(std::ffi::OsStr::new(self.name)) {
                Err("volume has no Trash".into())
            } else {
                self.inner.trash(path)
            }
        }
    }

    /// A batch that fails part-way says what already moved, so the model
    /// does not retry the whole batch — which would find those entries
    /// missing and be refused wholesale.
    #[tokio::test]
    async fn a_half_done_delete_batch_reports_what_already_moved() {
        let mut f = fx();
        f.ctx.trasher = Arc::new(RefusesOne {
            inner: MockTrasher::new(f._graveyard.path().to_path_buf()),
            name: "b.txt",
        });
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(f.grant.path().join(name), name).unwrap();
        }
        let err = run(
            &DeletePath,
            &f,
            json!({"paths": [p(&f, "a.txt"), p(&f, "b.txt"), p(&f, "c.txt")]}),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        let (failure, done) = msg
            .split_once("Already moved to the Trash")
            .expect("the error names what already moved");
        assert!(
            failure.contains("could not trash") && failure.contains("b.txt"),
            "{msg}"
        );
        assert!(done.contains("a.txt"), "{msg}");
        assert!(
            !done.contains("c.txt"),
            "never attempted, so never moved: {msg}"
        );
        assert!(
            !f.grant.path().join("a.txt").exists(),
            "a.txt moved before the failure"
        );
        assert!(
            f.grant.path().join("b.txt").exists(),
            "the failed entry stays"
        );
        assert!(
            f.grant.path().join("c.txt").exists(),
            "the batch stopped at the failure"
        );

        // Failing on the FIRST entry has nothing to report as moved.
        let mut f = fx();
        f.ctx.trasher = Arc::new(RefusesOne {
            inner: MockTrasher::new(f._graveyard.path().to_path_buf()),
            name: "a.txt",
        });
        std::fs::write(f.grant.path().join("a.txt"), "a").unwrap();
        let msg = run(&DeletePath, &f, json!({"paths": [p(&f, "a.txt")]}))
            .await
            .unwrap_err()
            .to_string();
        assert!(msg.contains("could not trash"), "{msg}");
        assert!(!msg.contains("Already moved"), "{msg}");
    }

    #[tokio::test]
    async fn every_fs_tool_refuses_paths_outside_grants() {
        let f = fx();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("o.txt"), "o").unwrap();
        let o = outside.path().join("o.txt").to_string_lossy().into_owned();

        assert!(run(&ReadFile, &f, json!({"path": o})).await.is_err());
        assert!(
            run(&WriteFile, &f, json!({"path": o, "content": "c"}))
                .await
                .is_err()
        );
        assert!(
            run(
                &EditFile,
                &f,
                json!({"path": o, "old_text": "o", "new_text": "n"})
            )
            .await
            .is_err()
        );
        assert!(
            run(
                &ListDir,
                &f,
                json!({"path": outside.path().to_string_lossy()})
            )
            .await
            .is_err()
        );
        assert!(
            run(
                &GlobFiles,
                &f,
                json!({"pattern": "*", "path": outside.path().to_string_lossy()})
            )
            .await
            .is_err()
        );
        assert!(
            run(
                &SearchFiles,
                &f,
                json!({"query": "o", "path": outside.path().to_string_lossy()})
            )
            .await
            .is_err()
        );
        assert!(
            run(
                &MovePath,
                &f,
                json!({"source": o, "destination": p(&f, "in.txt")})
            )
            .await
            .is_err()
        );
        assert!(run(&DeletePath, &f, json!({"paths": [o]})).await.is_err());
    }

    /// Copying reads content, so a symlink whose target is outside the
    /// grants must be refused — otherwise a link is a read-escape hatch.
    #[tokio::test]
    async fn copy_through_symlink_pointing_outside_is_refused() {
        let f = fx();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "PRIVATE KEY").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            f.grant.path().join("link.txt"),
        )
        .unwrap();

        let err = run(
            &MovePath,
            &f,
            json!({"source": p(&f, "link.txt"), "destination": p(&f, "leaked.txt"), "copy": true}),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ToolError::Sandbox(SandboxError::OutsideGrants)
        ));
        assert!(!f.grant.path().join("leaked.txt").exists());

        // A link pointing INSIDE the grants still copies fine.
        std::fs::write(f.grant.path().join("real.txt"), "fine").unwrap();
        std::os::unix::fs::symlink(
            f.grant.path().join("real.txt"),
            f.grant.path().join("ok-link.txt"),
        )
        .unwrap();
        run(
            &MovePath,
            &f,
            json!({"source": p(&f, "ok-link.txt"), "destination": p(&f, "copied.txt"), "copy": true}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(f.grant.path().join("copied.txt")).unwrap(),
            "fine"
        );
    }

    /// Overwriting is data destruction: the replaced file goes to the Trash,
    /// and the call is gated at Delete tier rather than plain Write.
    #[tokio::test]
    async fn overwriting_move_trashes_the_replaced_file() {
        let f = fx();
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "new.txt"), "content": "new"}),
        )
        .await
        .unwrap();
        std::fs::write(f.grant.path().join("budget.xlsx"), "IRREPLACEABLE").unwrap();

        let args = json!({
            "source": p(&f, "new.txt"),
            "destination": p(&f, "budget.xlsx"),
            "overwrite": true
        });
        assert_eq!(MovePath.tier_for(&args), RiskTier::Delete);
        assert!(MovePath.summarize(&args).contains("Trash"));

        let out = run(&MovePath, &f, args).await.unwrap();
        assert_eq!(out["replaced_existing"], true);
        assert_eq!(
            std::fs::read_to_string(f.grant.path().join("budget.xlsx")).unwrap(),
            "new"
        );
        // The old contents are recoverable, not destroyed.
        assert_eq!(
            std::fs::read_to_string(f._graveyard.path().join("budget.xlsx")).unwrap(),
            "IRREPLACEABLE"
        );

        // A non-overwriting move stays at Write tier.
        assert_eq!(
            MovePath.tier_for(&json!({"source": "a", "destination": "b"})),
            RiskTier::Write
        );
    }

    /// edit_file must not become a back door around the effective-deletion
    /// guard that write_file enforces.
    #[tokio::test]
    async fn edit_file_refuses_to_empty_a_large_file() {
        let f = fx();
        let body = "line of real content\n".repeat(400); // well over the guard
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "notes.md"), "content": body.clone()}),
        )
        .await
        .unwrap();

        let err = run(
            &EditFile,
            &f,
            json!({"path": p(&f, "notes.md"), "old_text": body, "new_text": ""}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("delete_path"));
        assert!(
            std::fs::read_to_string(f.grant.path().join("notes.md"))
                .unwrap()
                .len()
                > TRUNCATE_GUARD_MIN_EXISTING as usize
        );

        // Ordinary edits to the same file are unaffected.
        run(
            &EditFile,
            &f,
            json!({"path": p(&f, "notes.md"), "old_text": "line of real content", "new_text": "edited line", "replace_all": true}),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn copy_refuses_to_copy_a_directory_into_itself() {
        let f = fx();
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "proj/a.txt"), "content": "a"}),
        )
        .await
        .unwrap();
        let err = run(
            &MovePath,
            &f,
            json!({"source": p(&f, "proj"), "destination": p(&f, "proj/backup"), "copy": true}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("into itself"));
        assert!(!f.grant.path().join("proj/backup/backup").exists());
    }

    #[tokio::test]
    async fn a_binary_file_points_read_file_at_read_document() {
        let grant = TempDir::new().unwrap();
        let path = grant.path().join("report.docx");
        std::fs::write(&path, [0x50, 0x4B, 0x03, 0x04, 0xFF, 0xFE, 0x00, 0x80]).unwrap();
        let ctx = ToolCtx {
            guard: PathGuard::new([grant.path().to_path_buf()]).unwrap(),
            trasher: Arc::new(MockTrasher::new(grant.path().join("graveyard"))),
            backup: Arc::new(crate::sandbox::backup::BackupStore::new(
                grant.path().join("backups"),
                vec![grant.path().to_path_buf()],
            )),
            tmp_dir: grant.path().join("tmp"),
            pdf: Arc::new(crate::office::pdf::NoPdf),
        };
        let err = ReadFile
            .execute(
                json!({"path": path.to_string_lossy()}),
                &ctx,
                &ExecOpts::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "report.docx is not UTF-8 text, so read_file cannot show it. If it is a Word, Excel, PowerPoint, PDF, or CSV file, use read_document; text in another encoding must be re-saved as UTF-8 first"
        );
        assert_eq!(err.to_result_value()["error"]["type"], "failed");
    }

    /// The filter itself, apart from the loop: a format's tools are held
    /// back only while a skill of its name is listed, and come in once
    /// the log shows the task has turned to it.
    #[test]
    fn a_request_carries_a_formats_tools_only_once_the_task_turns_to_it() {
        use crate::storage::sessions::{SessionEntry, SkillHints};
        let r = crate::tools::ToolRegistry::standard();
        let skill = |name: &str| crate::skills::Skill {
            name: name.into(),
            description: String::new(),
            keywords: vec![],
            origin: crate::skills::Origin::Bundled,
            dir: "/nowhere".into(),
        };
        let all = ["docx", "xlsx", "pptx", "pdf"].map(skill);
        let names = |entries: &[SessionEntry], skills: &[crate::skills::Skill]| -> Vec<String> {
            r.offered(entries, skills)
                .into_iter()
                .map(|d| d.name)
                .collect()
        };

        assert_eq!(names(&[], &[]).len(), 21, "no skills listed: every tool");
        let held = names(&[], &all);
        assert_eq!(held.len(), 12);
        assert!(held.contains(&"read_document".to_string()));
        assert!(
            !held
                .iter()
                .any(|n| n.starts_with("create_") || n == "combine_pdf")
        );

        let asked = SessionEntry::User {
            id: "u".into(),
            ts: 0,
            content: "three PDFs into one".into(),
            queued: false,
            skill_hints: SkillHints {
                named: vec![],
                mentioned: vec!["pdf".into()],
            },
        };
        let with_pdf = names(&[asked], &all);
        assert_eq!(with_pdf.len(), 15);
        for tool in ["create_pdf", "edit_pdf", "combine_pdf"] {
            assert!(with_pdf.contains(&tool.to_string()));
        }
    }

    #[tokio::test]
    async fn the_text_tools_refuse_document_names_and_say_which_tools_to_use() {
        let f = fx();
        for (name, format) in [
            ("report.docx", "docx"),
            ("Budget.XLSX", "xlsx"),
            ("deck.pptx", "pptx"),
            ("form.pdf", "pdf"),
        ] {
            let write = json!({"path": p(&f, name), "content": "text"});
            let edit = json!({"path": p(&f, name), "old_text": "a", "new_text": "b"});
            let ctx = &f.ctx;
            for err in [
                WriteFile.check(&write, ctx).await.unwrap_err(),
                run(&WriteFile, &f, write.clone()).await.unwrap_err(),
                EditFile.check(&edit, ctx).await.unwrap_err(),
                run(&EditFile, &f, edit.clone()).await.unwrap_err(),
            ] {
                let message = err.to_string();
                assert!(
                    message.contains(&format!("create_{format} or edit_{format}")),
                    "{message}"
                );
                assert!(message.contains(&format!("load the {format} skill with use_skill")));
                assert!(message.contains(name));
            }
            assert!(!f.grant.path().join(name).exists());
        }
        for text in ["notes.md", "figures.csv", "docx", "report.docx.txt"] {
            let args = json!({"path": p(&f, text), "content": "text"});
            assert!(WriteFile.check(&args, &f.ctx).await.is_ok());
        }
    }

    #[test]
    fn registry_exposes_standard_set_in_stable_order() {
        let r = crate::tools::ToolRegistry::standard();
        let names = r.names();
        assert_eq!(
            names,
            vec![
                "read_file",
                "read_document",
                "create_xlsx",
                "edit_xlsx",
                "create_docx",
                "edit_docx",
                "create_pptx",
                "edit_pptx",
                "create_pdf",
                "edit_pdf",
                "combine_pdf",
                "write_file",
                "edit_file",
                "list_dir",
                "glob_files",
                "search_files",
                "move_path",
                "delete_path",
                "run_command",
                "ask_user",
                "update_plan"
            ]
        );
        assert_eq!(r.defs().len(), 21);
        assert!(r.get("read_file").is_some());
        assert!(r.get("nonexistent").is_none());
    }
}
