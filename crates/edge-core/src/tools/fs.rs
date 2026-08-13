//! Filesystem tools. Every path goes through the sandbox guard; deletion
//! goes through the Trasher (recoverable), never `remove_*`.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::tools::{
    ExecOpts, Tool, ToolCtx, ToolError, display_name, opt_bool, opt_str, opt_u64, req_str,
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
            description: "Read a text file from a working folder. Returns line-numbered content, and total_lines. Use offset/limit for large files; a read counts as having seen the whole file only when it starts at line 1 and returns truncated: false, which is what write_file requires before it will replace the file.".into(),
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
        let text =
            std::fs::read_to_string(&path).map_err(|e| ToolError::Io(format!("{raw}: {e}")))?;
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

/// How an existing text file is punctuated, so a whole-file rewrite can
/// put it back the way it was.
///
/// `read_file` hands the model line-by-line text: the carriage returns of
/// a CRLF file are gone, and so is the fact that a file ends without a
/// newline. A model writing back what it was shown would therefore
/// reformat every line of a Windows-authored document, and the staleness
/// check would be perfectly satisfied — the model DID read the whole file
/// (twenty-second round). Detected from the file being replaced rather
/// than announced to the model, because it is not the model's decision.
struct TextStyle {
    crlf: bool,
    final_newline: bool,
}

impl TextStyle {
    /// Read enough of `path` to tell. A prefix decides the line endings —
    /// a file mixing both has no convention to preserve — and the last
    /// byte decides the trailing newline, so this stays cheap on a large
    /// file.
    fn of(path: &std::path::Path) -> Option<Self> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(path).ok()?;
        let mut head = vec![0u8; 64 * 1024];
        let read = file.read(&mut head).ok()?;
        if read == 0 {
            return None;
        }
        let crlf = head[..read].windows(2).any(|w| w == b"\r\n");
        file.seek(SeekFrom::End(-1)).ok()?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last).ok()?;
        Some(Self {
            crlf,
            final_newline: last[0] == b'\n',
        })
    }

    /// Punctuate `content` the way the file was punctuated.
    fn apply(&self, content: &str) -> String {
        // Normalise first, so content that already carries CRLF (a model
        // echoing bytes from elsewhere) is not doubled.
        let mut out = content.replace("\r\n", "\n");
        if !self.final_newline && out.ends_with('\n') {
            out.pop();
        }
        if self.crlf {
            out = out.replace('\n', "\r\n");
        }
        out
    }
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
            description: "Create or overwrite a text file in a working folder. Parent directories are created as needed. If the file already exists, read all of it first, and read it again if anything may have changed it since — the whole file is replaced by what you send, so anything you have not read is deleted.".into(),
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
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs("'content' (string) is required".into()))?;
        let path = ctx.guard.resolve(raw)?;

        let existing_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let existed = existing_len > 0 || path.exists();
        let existing = TextStyle::of(&path);
        if existing_len >= TRUNCATE_GUARD_MIN_EXISTING && content.len() <= TRUNCATE_GUARD_MAX_NEW {
            return Err(ToolError::Failed(format!(
                "Refusing to overwrite {} ({existing_len} bytes) with near-empty content — that is an effective deletion. If the user wants it removed, use delete_path; otherwise write the full replacement content.",
                display_name(raw)
            )));
        }

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ToolError::Io(e.to_string()))?;
        }
        // Write the file back in its OWN line-ending convention. The model
        // composes a replacement from what read_file showed it, and that
        // rendering is line-by-line: a carriage return never reaches the
        // model, nor does the fact that a file ends without a newline. So
        // an ordinary "fix this heading" on a Windows-authored document
        // rewrote every line in it — a change the user never asked for, on
        // a card that said only "Write report.md" (twenty-second round).
        let body = existing.map_or_else(|| content.to_string(), |style| style.apply(content));
        std::fs::write(&path, &body).map_err(|e| ToolError::Io(format!("{raw}: {e}")))?;
        Ok(json!({
            "path": path.to_string_lossy(),
            "action": if existed { "overwrote" } else { "created" },
            "bytes": body.len(),
            // A file the assistant wrote is one it has seen whole — this is
            // what stops the file the task CREATED being exempt from the
            // rule, and what stops its own writes tripping it. Of the bytes
            // actually written, not of what was asked for: a digest of
            // anything else would not match the file it names, and the very
            // next write would be refused as stale.
            DIGEST: crate::digest::of_bytes(body.as_bytes()),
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
            description: "Replace exact text in a file. old_text must match exactly and be unique in the file unless replace_all is true.".into(),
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
        let old_text = req_str(&args, "old_text")?;
        let new_text = args
            .get("new_text")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs("'new_text' (string) is required".into()))?;
        let replace_all = opt_bool(&args, "replace_all", false);

        let path = ctx.guard.resolve(raw)?;
        let text =
            std::fs::read_to_string(&path).map_err(|e| ToolError::Io(format!("{raw}: {e}")))?;
        let count = text.matches(old_text).count();
        if count == 0 {
            return Err(ToolError::Failed(format!(
                "old_text not found in {} — re-read the file and match its current content exactly",
                display_name(raw)
            )));
        }
        if count > 1 && !replace_all {
            return Err(ToolError::Failed(format!(
                "old_text appears {count} times in {} — include more surrounding context to make it unique, or set replace_all",
                display_name(raw)
            )));
        }
        let updated = if replace_all {
            text.replace(old_text, new_text)
        } else {
            text.replacen(old_text, new_text, 1)
        };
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
            "replacements": if replace_all { count } else { 1 },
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
        let dest = ctx.guard.resolve(dest_raw)?;
        if dest.exists() && !overwrite {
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
        let replaced = if dest.exists() {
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
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        args.get("paths")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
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
        // Resolve everything first — refuse the whole batch if any path is
        // outside the grants, rather than partially trashing.
        let mut resolved = Vec::with_capacity(raws.len());
        for raw in &raws {
            resolved.push(ctx.guard.resolve_entry(raw)?);
        }
        let mut trashed = Vec::new();
        for p in &resolved {
            ctx.trasher
                .trash(p)
                .map_err(|e| ToolError::Failed(format!("could not trash {}: {e}", p.display())))?;
            trashed.push(p.to_string_lossy().into_owned());
        }
        Ok(
            json!({"trashed": trashed, "note": "Items were moved to the Trash and can be restored."}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::testutil::MockTrasher;
    use crate::sandbox::{PathGuard, SandboxError};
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

    /// Reviewer reproduction (2026-08-13, twenty-second round): the
    /// ordinary flow on a Windows-authored document. read_file shows the
    /// model line-by-line text, so a whole-file rewrite composed from what
    /// it saw would have converted every line ending in the file — a
    /// change the user never asked for, on a card that says only "Write
    /// report.md", with the staleness check fully satisfied.
    #[tokio::test]
    async fn a_rewrite_keeps_the_files_own_line_endings() {
        let f = fx();
        let file = f.grant.path().join("report.md");
        std::fs::write(&file, "one\r\ntwo\r\n").unwrap();

        // What the model saw had no carriage returns in it.
        let seen = run(&ReadFile, &f, json!({"path": p(&f, "report.md")}))
            .await
            .unwrap();
        assert!(!seen["content"].as_str().unwrap().contains('\r'));

        let out = run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "report.md"), "content": "one\ntwo revised\n"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "one\r\ntwo revised\r\n",
            "the file keeps the punctuation it had"
        );
        // And the digest names the bytes on disk, or the next write to
        // this file would be refused as stale.
        assert_eq!(
            out[DIGEST],
            json!(crate::digest::of_file(&file).unwrap()),
            "the digest is of what was written"
        );
    }

    /// The same for a file that ends without a newline: the model is never
    /// shown that it does, so writing one back is the tool's mistake, not
    /// the model's.
    #[tokio::test]
    async fn a_rewrite_does_not_add_a_final_newline() {
        let f = fx();
        let file = f.grant.path().join("note.txt");
        std::fs::write(&file, "no trailing newline").unwrap();
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "note.txt"), "content": "still none\n"}),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "still none");
    }

    /// A NEW file takes the content exactly as composed — there is no
    /// convention to preserve, and inventing one would be its own
    /// surprise.
    #[tokio::test]
    async fn a_new_file_is_written_exactly_as_composed() {
        let f = fx();
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "fresh.md"), "content": "one\ntwo\n"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(f.grant.path().join("fresh.md")).unwrap(),
            "one\ntwo\n"
        );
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
        run(
            &WriteFile,
            &f,
            json!({"path": p(&f, "budget.xlsx"), "content": "IRREPLACEABLE"}),
        )
        .await
        .unwrap();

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

    #[test]
    fn registry_exposes_standard_set_in_stable_order() {
        let r = crate::tools::ToolRegistry::standard();
        let names = r.names();
        assert_eq!(
            names,
            vec![
                "read_file",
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
        assert_eq!(r.defs().len(), 11);
        assert!(r.get("read_file").is_some());
        assert!(r.get("nonexistent").is_none());
    }
}
