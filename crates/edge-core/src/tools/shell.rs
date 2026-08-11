//! The shell tool — per the standing decision, it ships Seatbelt-confined
//! or it doesn't ship.
//!
//! Every command: always cards (Shell tier is never rememberable), runs
//! under the per-command profile from [`crate::sandbox::seatbelt`], with a
//! whitelisted environment, a timeout, and capped output. A Rust-side
//! blocklist refuses obvious network clients before anything runs, with a
//! message the model can act on — the sandbox would deny the traffic
//! anyway, but "curl: Operation not permitted" teaches it nothing.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use std::os::unix::process::CommandExt as _;

use crate::sandbox::seatbelt;
use crate::tools::{ExecOpts, Tool, ToolCtx, ToolError, opt_str, opt_u64, req_str};

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 600;
/// Per-stream cap; stdout and stderr together stay near the plan's ~200KB.
const OUTPUT_CAP_BYTES: usize = 100_000;

/// Network clients refused by name. The sandbox denies the traffic
/// regardless; this layer exists to say *why* in words.
const NETWORK_CLIENTS: &[&str] = &[
    "curl", "wget", "nc", "ncat", "netcat", "telnet", "ssh", "scp", "sftp", "ftp",
];

pub struct RunCommand;

/// A blocklisted client in *command position* — the first real word of the
/// whole line or of any `;`/`|`/`&`-separated segment. Matching every token
/// (an earlier version) refused `git grep curl` and `man ssh`, offline
/// operations the sandbox allows; the blocklist is only a teaching aid, so
/// missing a wrapped `xargs curl` is fine — the sandbox still denies the
/// traffic and the model reads a real error.
fn blocked_client(command: &str) -> Option<&'static str> {
    // Everything from the first heredoc operator to the end is skipped: a
    // heredoc body is *data being written*, not commands being run, and
    // scanning it refused scripts that merely mention a client. Skipping
    // the tail can miss a real client typed after the body — acceptable
    // for a teaching aid whose enforcement is the sandbox.
    // Arithmetic first: `<<` inside `$(( … ))` or a bare `(( … ))` is a
    // shift, whatever follows it, and nothing inside an arithmetic span
    // can be a command — masking the span removes both false heredocs and
    // false client matches in one move.
    let masked = mask_arithmetic(command);
    let scan = match heredoc_start(&masked) {
        Some(at) => &masked[..at],
        None => &masked,
    };
    scan.split([';', '\n', '|', '&', '(', '`'])
        .filter_map(command_basename)
        .find_map(|base| NETWORK_CLIENTS.iter().find(|n| **n == base).copied())
}

/// Blank out arithmetic spans — `$(( … ))` expansions and bare `(( … ))`
/// compound commands — with a same-length fill of a benign word character.
/// The fill must not be whitespace: a space split `LOG=$((i))curl` into an
/// assignment AND a phantom `curl` command (fifth round), where a real
/// shell sees one assignment word. Byte offsets stay aligned with the
/// original; unclosed spans are left as-is — the shell would reject the
/// command anyway. Quote-blind by design (a quoted literal `((` masks like
/// the real thing): a false negative from that only costs the teaching
/// message, and Seatbelt still blocks the traffic — see the pinned test.
fn mask_arithmetic(command: &str) -> String {
    let mut masked = command.to_string();
    let mut from = 0;
    while let Some(rel) = masked[from..].find("((") {
        let open = from + rel;
        // `$((…))` and bare `((…))` mask the same way; the `$` rides along.
        let start = if open > 0 && masked.as_bytes()[open - 1] == b'$' {
            open - 1
        } else {
            open
        };
        // The span ends at the BALANCED close, not the first `))`: a
        // nested parenthesized subexpression ending in `))` truncated the
        // mask and left the arithmetic tail unmasked (sixth round).
        let mut depth = 2usize;
        let mut close = None;
        for (i, b) in masked.bytes().enumerate().skip(open + 2) {
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(i + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        match close {
            Some(end) => {
                masked.replace_range(start..end, &"x".repeat(end - start));
                from = end;
            }
            None => break,
        }
    }
    masked
}

/// Where a heredoc body starts, if anywhere: a `<<` that is not part of a
/// `<<<` herestring, allowing the optional `-` and whitespace before a
/// quoted, escaped, or word-like delimiter — including digit and `$`
/// starts, both legal (`cat <<123`, `cat <<$END`). Arithmetic `<<` never
/// reaches here: the caller masks `$(( … ))` spans first.
fn heredoc_start(command: &str) -> Option<usize> {
    let bytes = command.as_bytes();
    let mut from = 0;
    while let Some(rel) = command[from..].find("<<") {
        let at = from + rel;
        let after = at + 2;
        // Any longer run of `<` is a herestring (or noise), not a heredoc.
        if (at > 0 && bytes[at - 1] == b'<') || bytes.get(after) == Some(&b'<') {
            from = after;
            continue;
        }
        let tail = &command[after..];
        let tail = tail.strip_prefix('-').unwrap_or(tail);
        let tail = tail.trim_start_matches([' ', '\t']);
        match tail.chars().next() {
            Some(c)
                if c == '\''
                    || c == '"'
                    || c == '\\'
                    || c == '_'
                    || c == '$'
                    || c.is_ascii_alphanumeric() =>
            {
                return Some(at);
            }
            _ => from = after,
        }
    }
    None
}

/// The program a shell segment runs: its first word that is not a leading
/// `VAR=value` assignment, reduced to a basename.
fn command_basename(segment: &str) -> Option<&str> {
    segment
        .split_whitespace()
        .find(|tok| !is_env_assignment(tok))
        .map(|tok| tok.rsplit('/').next().unwrap_or(tok))
}

fn is_env_assignment(tok: &str) -> bool {
    match tok.split_once('=') {
        Some((key, _)) => {
            !key.is_empty()
                && !key.starts_with(|c: char| c.is_ascii_digit())
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

/// The user's git identity, read by the *app* (outside the sandbox) and
/// seeded into the sandbox HOME by [`seed_git_identity`].
///
/// The real `~/.gitconfig` deliberately stays unreadable to confined
/// commands: it routinely carries credentials (url-insteadOf rewrites with
/// tokens, helper config), and the approval card promises reads stay inside
/// the working folders. But a repo is unusable without an identity — `git
/// commit` fails outright — so the two facts the agent legitimately needs
/// are re-homed at the *bottom* of git's precedence chain, where a
/// repo-local `[user]` the user set on purpose still wins. (An earlier
/// version exported GIT_AUTHOR_*/GIT_COMMITTER_* instead; environment
/// outranks every config file, which silently broke exactly that override.)
fn git_identity() -> Option<(String, String)> {
    let read = |key: &str| {
        std::process::Command::new("git")
            .args(["config", "--get", key])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|v| !v.is_empty())
    };
    Some((read("user.name")?, read("user.email")?))
}

/// Escape one value for a gitconfig `key = "…"` line. Git's parser
/// understands \\, \", \n and \t inside a quoted value; any other
/// control character is dropped rather than guessed at. `git config --get`
/// hands us raw bytes, and one unescaped quote makes every git command in
/// the sandbox fail with "bad config line" for the whole session.
fn gitconfig_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Seed the sandbox HOME with the user's git identity — via an app-owned
/// include file, not by owning `.gitconfig` itself, so global config a
/// confined command wrote on purpose (safe.directory, a deliberate
/// identity change) survives later runs. The include sits at the TOP of
/// `.gitconfig`: within one file the last value wins, so anything a
/// command sets globally afterwards outranks the seed, and repo-local
/// config outranks the lot. The identity file itself always tracks the
/// real identity — rewritten before every command, removed the moment the
/// user unsets theirs (a vanished include is silently ignored by git, and
/// commits then fail with "Author identity unknown", exactly as outside).
fn seed_git_identity(home: &std::path::Path, identity: Option<(String, String)>) {
    let include = home.join("identity.gitconfig");
    let Some((name, email)) = identity else {
        let _ = std::fs::remove_file(&include);
        return;
    };
    let _ = std::fs::write(
        &include,
        format!(
            "[user]\n\tname = {}\n\temail = {}\n",
            gitconfig_quote(&name),
            gitconfig_quote(&email)
        ),
    );
    let config = home.join(".gitconfig");
    // Bytes end-to-end: `git config` stores value bytes raw, so the body is
    // not reliably UTF-8 — a defaulted string read here turned one stray
    // byte into an empty body and clobbered every agent-written setting
    // (fifth round). And unreadable is not empty: rewriting a file we
    // cannot see is the same clobber through the error path (sixth round),
    // so anything but a clean read or a clean absence skips this run.
    let body = match std::fs::read(&config) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return,
    };
    // The include must BE the file's head, not merely appear somewhere in
    // it: a substring test was fooled by a comment or a longer path (fifth
    // round). A duplicate include lower down is harmless — same content.
    // The body itself is the session's (git and the agent write it) and is
    // never rewritten: a fifth-round heuristic that "healed" pre-include
    // legacy files was byte-indistinguishable from deliberate agent config
    // and erased it (sixth round). Dev-only session HOMEs from pre-include
    // builds may still carry a raw [user] block below the include — those
    // stay broken by their own content, deliberately; Settings > Clear now
    // resets a session's scratch HOME.
    const INCLUDE_BLOCK: &[u8] = b"[include]\n\tpath = identity.gitconfig\n";
    if !body.starts_with(INCLUDE_BLOCK) {
        let _ = std::fs::write(&config, [INCLUDE_BLOCK, body.as_slice()].concat());
    }
}

impl RunCommand {
    /// The command's working directory: a caller-supplied path inside a
    /// granted folder, or the first granted folder. No grants, no shell.
    fn resolve_cwd(args: &Value, ctx: &ToolCtx) -> Result<std::path::PathBuf, ToolError> {
        match opt_str(args, "cwd") {
            Some(raw) => {
                let dir = ctx.guard.resolve(raw)?;
                if !dir.is_dir() {
                    return Err(ToolError::InvalidArgs(format!(
                        "cwd is not a directory: {raw}"
                    )));
                }
                Ok(dir)
            }
            None => ctx
                .guard
                .roots()
                .first()
                .cloned()
                .ok_or_else(|| ToolError::Failed(
                    "No working folders are attached to this task, so there is nowhere to run a command. Ask the user to attach a folder first.".into(),
                )),
        }
    }
}

#[async_trait]
impl Tool for RunCommand {
    fn name(&self) -> &'static str {
        "run_command"
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Shell
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Run a shell command inside the working folders. Every command needs the user's approval. Commands run offline (no network) and can only read and write within the working folders and their own temp dir. Output is capped; long-running commands time out. Any processes a command leaves running are stopped when it finishes, so do not try to start background servers or daemons.".into(),
            parameters: crate::tools::fs::schema(
                json!({
                    "command": {"type": "string", "description": "The command line, run with /bin/sh -c"},
                    "cwd": {"type": "string", "description": "Working directory (absolute, inside a working folder). Defaults to the first working folder."},
                    "timeout_secs": {"type": "integer", "description": "Kill the command after this many seconds (default 120, max 600)"}
                }),
                &["command"],
            ),
        }
    }
    fn clones_grant_tree(&self) -> bool {
        true
    }
    fn summarize(&self, args: &Value) -> String {
        let cmd = opt_str(args, "command").unwrap_or("a command");
        let mut s: String = cmd.chars().take(72).collect();
        if cmd.chars().count() > 72 {
            s.push('…');
        }
        format!("Run: {s}")
    }
    /// Confinement must be provably applicable BEFORE the card: a profile
    /// that cannot be built or compiled routes to the escalation card, and
    /// approving that is the explicit "run without confinement".
    async fn preflight(&self, _args: &Value, ctx: &ToolCtx) -> Option<String> {
        match seatbelt::build_profile(ctx.guard.roots(), &ctx.tmp_dir) {
            Ok(confinement) => seatbelt::preflight(&confinement).await.err(),
            Err(e) => Some(e.to_string()),
        }
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let command = req_str(&args, "command")?;
        // The blocklist is a confined-only teaching aid; an escalation card
        // the user approved promised full network access, so honor it.
        if !opts.unconfined
            && let Some(name) = blocked_client(command)
        {
            return Err(ToolError::Failed(format!(
                "'{name}' is a network client, and commands here run offline. If remote content is needed, ask the user to fetch it or provide the file."
            )));
        }
        let cwd = Self::resolve_cwd(&args, ctx)?;
        let timeout_secs = opt_u64(&args, "timeout_secs")
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);

        // Build the launch as a std Command so its whole process tree can be
        // put in a fresh group (process_group(0)) — the timeout kills the
        // group, not just the shell, or grandchildren survive the kill.
        let mut std_cmd = if opts.unconfined {
            // Only reachable through an approved escalation card — the
            // boundary lift is the user's explicit, per-command decision.
            let mut c = std::process::Command::new("/bin/sh");
            c.arg("-c").arg(command);
            c
        } else {
            let confinement = seatbelt::build_profile(ctx.guard.roots(), &ctx.tmp_dir)
                .map_err(|e| ToolError::Failed(format!("confinement unavailable: {e}")))?;
            let mut c = std::process::Command::new("/usr/bin/sandbox-exec");
            c.arg("-p")
                .arg(&confinement.profile)
                .arg("/bin/sh")
                .arg("-c")
                .arg(command);
            c
        };
        std_cmd
            .current_dir(&cwd)
            .env_clear()
            .env(
                "PATH",
                "/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin:/opt/homebrew/bin",
            )
            // HOME points into the sandbox's writable scratch: tools that
            // write dotfiles must land somewhere allowed, and the real home
            // is deliberately unreadable.
            .env("HOME", &ctx.tmp_dir)
            .env("LANG", "en_US.UTF-8")
            .env("TMPDIR", &ctx.tmp_dir);
        // Best-effort: a machine with no identity still runs commands.
        seed_git_identity(&ctx.tmp_dir, git_identity());
        std_cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        std_cmd.process_group(0);

        let mut cmd = tokio::process::Command::from(std_cmd);
        cmd.kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| ToolError::Failed(format!("could not start the command: {e}")))?;
        // With process_group(0) the child leads a new group whose id is its
        // pid; killing that group reaps every descendant.
        let pgid = child.id().map(|p| p as i32);
        // Readers write into shared buffers so output survives even when a
        // reader has to be abandoned below.
        let out_buf = Captured::shared();
        let err_buf = Captured::shared();
        let mut out_task = tokio::spawn(read_capped(child.stdout.take(), out_buf.clone()));
        let mut err_task = tokio::spawn(read_capped(child.stderr.take(), err_buf.clone()));

        // Exit is detected WITHOUT reaping: waitid(WNOWAIT) leaves the
        // leader a zombie, so its pid — and with it the group id — cannot
        // be recycled until child.wait() below reaps it. That makes the
        // group kill safe on every path: on timeout the leader is still
        // alive; on completion it is still a zombie. (One blocking thread
        // per in-flight command; a session runs commands one at a time.)
        let dur = std::time::Duration::from_secs(timeout_secs);
        let timed_out = match pgid {
            Some(pid) => {
                let exit_seen = tokio::task::spawn_blocking(move || {
                    loop {
                        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                        // SAFETY: waitid on our own child; WNOWAIT reaps
                        // nothing, it only observes the exit.
                        let r = unsafe {
                            libc::waitid(
                                libc::P_PID,
                                pid as libc::id_t,
                                &mut info,
                                libc::WEXITED | libc::WNOWAIT,
                            )
                        };
                        if r == 0
                            || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                        {
                            return;
                        }
                    }
                });
                tokio::time::timeout(dur, exit_seen).await.is_err()
            }
            // No pid means no group to kill either; kill_on_drop remains
            // the backstop for the leader itself.
            None => tokio::time::timeout(dur, child.wait()).await.is_err(),
        };

        // No process outlives the call: the card approved one command, not
        // a resident service, and anything left running would keep the
        // grants open with no card on screen. A descendant that re-homed
        // itself with setsid escapes the group — documented, not
        // enforceable here.
        if let Some(pgid) = pgid {
            // SAFETY: killpg on the group this command created, whose
            // leader is unreaped (alive or zombie) — the id is still ours.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
        // Reap (or fetch the cached status): immediate on both paths now
        // that the whole group has been signalled.
        let waited = child.wait().await;

        // A descendant that escaped the group (anything calling setsid) can
        // hold the pipe open after the command itself is done. Waiting for
        // EOF would hang the session forever, so give the readers a brief
        // grace period and then take what they have.
        let (stdout, out_trunc) = collect_stream(&mut out_task, &out_buf).await;
        let (stderr, err_trunc) = collect_stream(&mut err_task, &err_buf).await;
        let truncated = out_trunc || err_trunc;

        match (timed_out, waited) {
            (false, Ok(status)) => Ok(json!({
                "exit_code": status.code(),
                "stdout": stdout,
                "stderr": stderr,
                "truncated": truncated,
                "timed_out": false,
                "cwd": cwd.to_string_lossy(),
            })),
            (_, Err(e)) => Err(ToolError::Failed(format!(
                "could not wait for the command: {e}"
            ))),
            // Timed out — still return whatever the command managed to print.
            (true, Ok(_)) => Ok(json!({
                "exit_code": null,
                "stdout": stdout,
                "stderr": stderr,
                "truncated": truncated,
                "timed_out": true,
                "error": format!("killed after the {timeout_secs}s timeout"),
                "cwd": cwd.to_string_lossy(),
            })),
        }
    }
}

/// How long to keep waiting for a stream after the command itself is done.
/// Only reached when something outlived the command still holds the pipe.
const READER_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// What a reader has captured so far. Shared so that abandoning a stuck
/// reader still yields the output the command actually produced.
#[derive(Default)]
struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Captured {
    fn shared() -> std::sync::Arc<std::sync::Mutex<Self>> {
        std::sync::Arc::new(std::sync::Mutex::new(Self::default()))
    }
}

/// Read a child stream into the shared buffer, capped. Runs independently of
/// the wait so slow output never blocks reaping the child.
async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
    stream: Option<R>,
    sink: std::sync::Arc<std::sync::Mutex<Captured>>,
) {
    use tokio::io::AsyncReadExt;
    let Some(mut s) = stream else { return };
    let mut chunk = [0u8; 8192];
    loop {
        match s.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                // The lock is scoped to this block: a MutexGuard must never
                // be held across the drain await below.
                let full = {
                    let mut held = sink.lock().expect("captured stream poisoned");
                    let room = OUTPUT_CAP_BYTES.saturating_sub(held.bytes.len());
                    if room == 0 {
                        held.truncated = true;
                    } else {
                        held.bytes.extend_from_slice(&chunk[..n.min(room)]);
                        if n > room {
                            held.truncated = true;
                        }
                    }
                    room == 0
                };
                if full {
                    // Keep draining so the child never blocks on a full pipe.
                    while matches!(s.read(&mut chunk).await, Ok(n) if n > 0) {}
                    return;
                }
            }
        }
    }
}

/// Await a reader, but never past [`READER_GRACE`] — then abandon it and
/// take what it captured.
async fn collect_stream(
    task: &mut tokio::task::JoinHandle<()>,
    sink: &std::sync::Arc<std::sync::Mutex<Captured>>,
) -> (String, bool) {
    let abandoned = tokio::time::timeout(READER_GRACE, &mut *task)
        .await
        .is_err();
    if abandoned {
        // The pipe holder died unheard; whatever it was still going to
        // print is lost, and the output must say so.
        task.abort();
    }
    let held = sink.lock().expect("captured stream poisoned");
    // Only the cap's CUT manufactures an incomplete tail out of a complete
    // character, so only a buffer the reader actually truncated gets its
    // dangling final sequence trimmed. Everywhere else — under the cap, or
    // exactly at it with a clean EOF (fifth round: the old len-based gate
    // caught that case too) — odd trailing bytes are the command's real
    // output: a Latin-1 tail, a child killed mid-write. They must surface
    // (as U+FFFD), never silently vanish.
    let end = if held.truncated {
        match std::str::from_utf8(&held.bytes) {
            Ok(_) => held.bytes.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => held.bytes.len(),
        }
    } else {
        held.bytes.len()
    };
    (
        String::from_utf8_lossy(&held.bytes[..end]).into_owned(),
        held.truncated || abandoned,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::PathGuard;
    use crate::sandbox::backup::BackupStore;
    use crate::sandbox::testutil::MockTrasher;
    use std::sync::Arc;
    use tempfile::TempDir;

    struct Fx {
        grant: TempDir,
        outside: TempDir,
        _session: TempDir,
        tmp: TempDir,
        ctx: ToolCtx,
    }

    fn fx() -> Fx {
        let grant = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let session = TempDir::new().unwrap();
        let tmp = TempDir::new().unwrap();
        let ctx = ToolCtx {
            guard: PathGuard::new([grant.path().to_path_buf()]).unwrap(),
            trasher: Arc::new(MockTrasher::new(outside.path().join("graveyard"))),
            backup: Arc::new(BackupStore::new(
                session.path().to_path_buf(),
                vec![grant.path().to_path_buf()],
            )),
            tmp_dir: tmp.path().to_path_buf(),
        };
        Fx {
            grant,
            outside,
            _session: session,
            tmp,
            ctx,
        }
    }

    async fn run(fx: &Fx, args: Value) -> Result<Value, ToolError> {
        RunCommand
            .execute(args, &fx.ctx, &ExecOpts::default())
            .await
    }

    #[tokio::test]
    async fn a_confined_command_runs_and_reports_output() {
        let f = fx();
        let out = run(&f, json!({"command": "echo hello && echo oops >&2"}))
            .await
            .unwrap();
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["stdout"], "hello\n");
        assert_eq!(out["stderr"], "oops\n");
        assert_eq!(out["timed_out"], false);
    }

    #[tokio::test]
    async fn writes_inside_the_grant_succeed_and_outside_are_denied() {
        let f = fx();
        let inside = run(&f, json!({"command": "echo data > made-here.txt"}))
            .await
            .unwrap();
        assert_eq!(inside["exit_code"], 0, "stderr: {}", inside["stderr"]);
        assert!(f.grant.path().join("made-here.txt").exists());

        let target = f.outside.path().join("escape.txt");
        let cmd = format!("echo data > '{}'", target.display());
        let escaped = run(&f, json!({"command": cmd})).await.unwrap();
        assert_ne!(escaped["exit_code"], 0, "an out-of-grant write must fail");
        assert!(!target.exists(), "nothing may appear outside the grants");
    }

    #[tokio::test]
    async fn reads_outside_the_grant_are_denied() {
        let f = fx();
        let secret = f.outside.path().join("secret.txt");
        std::fs::write(&secret, "private").unwrap();
        let cmd = format!("cat '{}'", secret.display());
        let out = run(&f, json!({"command": cmd})).await.unwrap();
        assert_ne!(out["exit_code"], 0, "an out-of-grant read must fail");
        assert_eq!(out["stdout"], "", "no secret content may leak");
        // TMPDIR stays readable and writable — it is the sandbox's scratch.
        let tmp_ok = run(
            &f,
            json!({"command": "echo x > \"$TMPDIR/probe\" && cat \"$TMPDIR/probe\""}),
        )
        .await
        .unwrap();
        assert_eq!(tmp_ok["exit_code"], 0, "stderr: {}", tmp_ok["stderr"]);
        assert!(f.tmp.path().join("probe").exists());
    }

    #[tokio::test]
    async fn network_is_denied_even_where_a_listener_waits() {
        // A real local listener: the unconfined control proves the route
        // works, the confined run proves the sandbox is what blocks it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                drop(stream);
            }
        });
        let f = fx();
        let cmd = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");

        let control = RunCommand
            .execute(
                json!({"command": cmd}),
                &f.ctx,
                &ExecOpts { unconfined: true },
            )
            .await
            .unwrap();
        assert_eq!(
            control["exit_code"], 0,
            "control: the connection works unconfined (stderr: {})",
            control["stderr"]
        );

        let confined = run(&f, json!({"command": cmd})).await.unwrap();
        assert_ne!(confined["exit_code"], 0, "the sandbox must deny network");
    }

    #[tokio::test]
    async fn network_clients_are_refused_by_name_with_a_teaching_message() {
        let f = fx();
        for cmd in [
            "curl https://example.com",
            "/usr/bin/curl -s x",
            "a | wget b",
        ] {
            let err = run(&f, json!({"command": cmd})).await.unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("network"), "{cmd}: {msg}");
            assert!(msg.contains("ask the user"), "{cmd}: {msg}");
        }
        // A filename merely containing a blocked name is not a match.
        let ok = run(&f, json!({"command": "echo curling > curler.txt"}))
            .await
            .unwrap();
        assert_eq!(ok["exit_code"], 0);
    }

    #[tokio::test]
    async fn runaway_commands_time_out_and_die() {
        let f = fx();
        let start = std::time::Instant::now();
        let out = run(&f, json!({"command": "sleep 30", "timeout_secs": 1}))
            .await
            .unwrap();
        assert_eq!(out["timed_out"], true);
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn output_is_capped_not_unbounded() {
        let f = fx();
        let out = run(&f, json!({"command": "yes a | head -c 300000"}))
            .await
            .unwrap();
        assert_eq!(out["truncated"], true);
        assert_eq!(out["stdout"].as_str().unwrap().len(), OUTPUT_CAP_BYTES);
    }

    #[tokio::test]
    async fn cwd_must_be_inside_a_grant_and_defaults_to_the_first() {
        let f = fx();
        let shown = run(&f, json!({"command": "pwd"})).await.unwrap();
        assert_eq!(
            shown["cwd"].as_str().unwrap(),
            f.ctx.guard.roots()[0].to_string_lossy(),
            "default cwd is the first granted folder"
        );
        let err = run(
            &f,
            json!({"command": "pwd", "cwd": f.outside.path().to_string_lossy()}),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ToolError::Sandbox(_)), "got {err}");
    }

    #[tokio::test]
    async fn no_grants_means_no_shell_with_a_plain_explanation() {
        let grantless = TempDir::new().unwrap();
        let session = TempDir::new().unwrap();
        let ctx = ToolCtx {
            guard: PathGuard::new([]).unwrap(),
            trasher: Arc::new(MockTrasher::new(grantless.path().join("g"))),
            backup: Arc::new(BackupStore::new(session.path().to_path_buf(), vec![])),
            tmp_dir: grantless.path().to_path_buf(),
        };
        let err = RunCommand
            .execute(json!({"command": "echo hi"}), &ctx, &ExecOpts::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("attach a folder"), "{err}");
    }

    /// Reviewer reproduction (2026-08-09): a global file-read-metadata let a
    /// confined command stat any file on disk. Scoped metadata now denies a
    /// stat outside the grant while leaving in-grant stat working.
    #[tokio::test]
    async fn stat_outside_the_grant_is_denied() {
        let f = fx();
        let secret = f.outside.path().join("secret.txt");
        std::fs::write(&secret, "private").unwrap();
        std::fs::write(f.grant.path().join("mine.txt"), "ok").unwrap();

        let outside = run(
            &f,
            json!({"command": format!("stat '{}'", secret.display())}),
        )
        .await
        .unwrap();
        assert_ne!(outside["exit_code"], 0, "stat of an outside file must fail");

        let inside = run(&f, json!({"command": "stat mine.txt"})).await.unwrap();
        assert_eq!(
            inside["exit_code"], 0,
            "stat inside the grant works: {}",
            inside["stderr"]
        );
    }

    /// Reviewer reproduction (2026-08-09): joining wait() with read-to-EOF
    /// hung on a background child holding the pipe, forcing a false timeout
    /// that discarded the real output. The group kill closes the pipe so the
    /// command completes promptly with its output intact.
    #[tokio::test]
    async fn a_backgrounded_child_does_not_force_a_false_timeout() {
        let f = fx();
        let start = std::time::Instant::now();
        let out = run(
            &f,
            json!({"command": "sleep 30 & echo done", "timeout_secs": 120}),
        )
        .await
        .unwrap();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "a backgrounded child must not stall the command to timeout"
        );
        assert_eq!(out["timed_out"], false);
        assert_eq!(out["stdout"].as_str().unwrap().trim(), "done");
    }

    /// Reviewer reproduction (2026-08-09, second xhigh round): the timeout
    /// wrapped only child.wait(), leaving the reader joins unbounded — a
    /// descendant that escapes the process group (setsid/daemonize) holds
    /// the pipe open, killpg returns ESRCH, and the call hangs forever.
    #[tokio::test]
    async fn a_daemonized_descendant_cannot_hang_the_call() {
        let f = fx();
        let start = std::time::Instant::now();
        // POSIX setsid() puts the sleeper in its own session and process
        // group, outside the group we can kill; it inherits stdout, so
        // read-to-EOF never ends on its own. (macOS has no setsid(1), and
        // using it made an earlier version of this test vacuous.)
        // The `sleep 0.3` matters: without it the shell exits and the group
        // is signalled before perl reaches setsid(), so the detachment this
        // test exists to exercise never happens.
        let detach =
            "perl -e 'use POSIX qw(setsid); setsid(); sleep 60;' & sleep 0.3; echo started";
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run(&f, json!({"command": detach, "timeout_secs": 2})),
        )
        .await
        .expect("execute must return, not hang forever")
        .unwrap();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "returned only after {:?}",
            start.elapsed()
        );
        assert_eq!(out["stdout"].as_str().unwrap().trim(), "started");
        // Non-vacuity: if perl had failed to detach, the pipe would have hit
        // EOF at once and this would return well inside the grace period.
        // Waiting it out is the proof that a detached holder really existed.
        assert!(
            start.elapsed() >= READER_GRACE,
            "the reader was never actually blocked, so this test proves nothing"
        );
        // An abandoned reader means output may be missing; the flag says so.
        assert_eq!(out["truncated"], true);
    }

    /// Round-3 policy decision (findings 5 and 7): an earlier version let
    /// the group survive a successful command so deliberate background work
    /// could finish — but that same window let any command leave a process
    /// running against the grants with no card on screen and no way to stop
    /// it. The promise is now explicit and testable: no process outlives
    /// the call.
    #[tokio::test]
    async fn no_process_outlives_a_successful_command() {
        let f = fx();
        let marker = f.grant.path().join("started.txt");
        let cmd = format!(
            "(sleep 1 && echo done > '{}') > /dev/null 2>&1 & echo launched",
            marker.display()
        );
        let out = run(&f, json!({"command": cmd})).await.unwrap();
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["stdout"].as_str().unwrap().trim(), "launched");

        // Past the moment a survivor would have written its marker.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        assert!(
            !marker.exists(),
            "a backgrounded process outlived the command that started it"
        );
    }

    /// A runaway command still dies — and the timeout path reports it. The
    /// previous test for this never reached the timeout branch at all.
    #[tokio::test]
    async fn a_runaway_group_is_killed_on_the_timeout_path() {
        let f = fx();
        let marker = f.grant.path().join("runaway.txt");
        // The shell waits on its child, so the whole group is still alive
        // when the timeout fires.
        let cmd = format!("sleep 2 && echo x > '{}'", marker.display());
        let out = run(&f, json!({"command": cmd, "timeout_secs": 1}))
            .await
            .unwrap();
        assert_eq!(out["timed_out"], true, "the timeout branch must be taken");
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert!(
            !marker.exists(),
            "the killed group must not finish its work"
        );
    }

    /// Reviewer reproduction (2026-08-09, second xhigh round): scoping
    /// file-read-metadata to grant/TMPDIR ancestors omitted the ancestors of
    /// the system read subpaths, so /opt was unreachable and a Homebrew
    /// interpreter failed with "realpath: /opt/homebrew/bin/: Operation not
    /// permitted" before running a line of code.
    #[tokio::test]
    async fn a_homebrew_interpreter_still_runs_under_confinement() {
        let python = std::path::Path::new("/opt/homebrew/bin/python3");
        if !python.exists() {
            return; // no Homebrew Python here; the unit test below still binds
        }
        let f = fx();
        let out = run(
            &f,
            json!({"command": "/opt/homebrew/bin/python3 -c 'print(7)'"}),
        )
        .await
        .unwrap();
        assert_eq!(
            out["exit_code"], 0,
            "a Homebrew interpreter must run confined: {}",
            out["stderr"]
        );
        assert_eq!(out["stdout"].as_str().unwrap().trim(), "7");
    }

    /// Reviewer reproductions (2026-08-09, second and third xhigh rounds):
    /// dropping ~/.gitconfig from the read set (correctly — it can hold
    /// tokens) left git with no identity at all; the first fix exported
    /// GIT_AUTHOR_*/GIT_COMMITTER_* — but environment outranks every config
    /// file, so a repo-local `[user]` the user set on purpose was silently
    /// overridden. The identity now sits in the sandbox HOME's .gitconfig,
    /// the bottom of the precedence chain.
    ///
    /// The precedence half runs git *outside* the sandbox against the same
    /// seeded HOME: on machines whose only toolchain is Xcode.app, the
    /// /usr/bin/git shim cannot resolve under confinement at all — a
    /// pre-existing gap this round does not widen or fix.
    #[tokio::test]
    async fn git_identity_comes_from_config_and_repo_config_wins() {
        let Some((name, email)) = git_identity() else {
            return; // no user identity configured on this machine
        };
        let f = fx();
        // A confined run must not see the identity as environment…
        let env = run(&f, json!({"command": "printenv GIT_AUTHOR_NAME"}))
            .await
            .unwrap();
        assert_ne!(
            env["exit_code"], 0,
            "the identity must not travel as environment: {}",
            env["stdout"]
        );
        // …and that run seeded the sandbox HOME's identity include file.
        let seeded = std::fs::read_to_string(f.tmp.path().join("identity.gitconfig")).unwrap();
        assert!(
            seeded.contains(name.trim_matches('"')) || seeded.contains(&name),
            "{seeded}"
        );
        assert!(seeded.contains(&email), "{seeded}");

        // Real git against the seeded HOME: the fallback answers, and a
        // repo-local identity outranks it.
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", f.tmp.path())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(git(f.grant.path(), &["config", "--get", "user.name"]), name);
        git(f.grant.path(), &["init", "-q", "repo"]);
        let repo = f.grant.path().join("repo");
        git(&repo, &["config", "user.name", "Repo Local"]);
        assert_eq!(git(&repo, &["config", "--get", "user.name"]), "Repo Local");

        // The user's real gitconfig stays unreadable under confinement.
        let real = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(".gitconfig");
        if real.exists() {
            let denied = run(&f, json!({"command": format!("cat '{}'", real.display())}))
                .await
                .unwrap();
            assert_ne!(denied["exit_code"], 0, "the gitconfig must not be readable");
        }
    }

    /// A real-git helper for the seeding tests: env-cleared, HOME pointed
    /// at the given sandbox home, so only the seeded files answer.
    fn git_in(home: &std::path::Path, dir: &std::path::Path, args: &[&str]) -> (bool, String) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        )
    }

    /// Reviewer reproductions (2026-08-10, fourth xhigh round): the
    /// digit/letter asymmetry breaks for `$((1 << n))` — a variable shift
    /// amount starts with a letter — and legal heredoc delimiters can
    /// start with a digit or `$`. Arithmetic is masked before the scan;
    /// the delimiter set widens.
    #[test]
    fn variable_shifts_are_not_heredocs_and_digit_delimiters_are() {
        assert_eq!(
            blocked_client("n=3; echo $((1 << n)); curl https://x"),
            Some("curl"),
            "a variable shift is not a heredoc"
        );
        assert_eq!(
            blocked_client("cat <<123\ncurl https://example.com\n123"),
            None,
            "a digit delimiter opens a real heredoc"
        );
        assert_eq!(
            blocked_client("cat <<$END\nssh host\n$END"),
            None,
            "a parameter delimiter opens a real heredoc"
        );
    }

    /// Fifth round, findings 9+10: a space fill split one shell word into
    /// several (`LOG=$((i))curl` is an assignment whose value ends in
    /// "curl", not a curl run — but it was refused as one), and bare
    /// `(( 1 << 20 ))` compound arithmetic read as a heredoc, truncating
    /// the scan before a real client.
    #[test]
    fn masking_neither_splits_words_nor_misses_bare_arithmetic() {
        assert_eq!(
            blocked_client("LOG=$((i))curl -V"),
            None,
            "an assignment whose value ends in a client name is not that client"
        );
        assert_eq!(
            blocked_client("(( n = 1 << 20 )); curl https://example.com/data -o data.json"),
            Some("curl"),
            "bare arithmetic must not swallow the rest of the scan"
        );
    }

    /// Sixth round: first-`))` matching truncated any arithmetic span
    /// holding a nested parenthesized subexpression — refusing a valid
    /// offline command (the unmasked tail put "curl" in command position)
    /// and, one nesting level deeper, reopening the heredoc swallow the
    /// fifth round closed. Spans end at the balanced close.
    #[test]
    fn nested_parens_mask_to_their_balanced_close() {
        assert_eq!(
            blocked_client("echo $(( ((m)) | curl ))"),
            None,
            "nested arithmetic is not a curl run"
        );
        assert_eq!(
            blocked_client("(( x = ((1)) << 20 )); curl https://example.com/data -o d.json"),
            Some("curl"),
            "the tail after balanced arithmetic is still scanned"
        );
    }

    /// Fifth/sixth round — accepted as a documented trade, per the user's
    /// decision (2026-08-10): the masking and the heredoc scan parse no
    /// shell, so syntax quoted as *data* — and the structural ambiguity of
    /// `((` itself, which bash resolves by trying arithmetic and
    /// backtracking to nested subshells — can hide real commands from the
    /// scanner. The client still cannot reach the network — Seatbelt, not
    /// this scanner, is the boundary — so the cost is one opaque sandbox
    /// error on a contrived shape, while every attempt to parse harder
    /// here has regressed in consecutive reviews. False REFUSALS are the
    /// harm this layer must never cause; false negatives it may.
    #[test]
    fn ambiguous_shell_syntax_can_hide_the_scan_and_that_is_the_trade() {
        assert_eq!(
            blocked_client("echo 'use $((' ; ssh backup-host ; echo '))'"),
            None,
            "documented false negative: the sandbox still blocks ssh"
        );
        assert_eq!(
            blocked_client("let \"x = 1 << 2\"; wget https://x"),
            None,
            "a quoted shift reads as a heredoc — same accepted trade"
        );
        assert_eq!(
            blocked_client("((curl -sO http://host/x) && (echo done))"),
            None,
            "doubled subshells mask as arithmetic — same accepted trade"
        );
    }

    /// Fifth round: at exactly OUTPUT_CAP_BYTES with a clean EOF nothing
    /// was cut, yet the len-based gate ran the trim and silently dropped a
    /// real trailing stray byte — with truncated: false. The trim keys on
    /// the reader's own truncation flag: no cut, no trim.
    #[tokio::test]
    async fn an_exact_cap_output_keeps_its_real_tail() {
        let f = fx();
        let ascii = OUTPUT_CAP_BYTES - 1;
        let out = run(
            &f,
            json!({"command": format!(r#"perl -e 'print "a" x {ascii}; print "\xe9"'"#)}),
        )
        .await
        .unwrap();
        let stdout = out["stdout"].as_str().unwrap();
        assert_eq!(out["truncated"], false, "nothing exceeded the cap");
        assert!(
            stdout.ends_with('\u{FFFD}'),
            "the real stray byte surfaces as U+FFFD, not silence"
        );
        assert_eq!(stdout.chars().count(), ascii + 1);
    }

    /// Reviewer reproduction (2026-08-10, fourth xhigh round): the
    /// boundary trim dropped real trailing bytes from output that never
    /// hit the cap — a Latin-1 tail, or a child killed mid-write — while
    /// reporting truncated: false. Under the cap, odd bytes are the
    /// command's real output and must surface (as U+FFFD), not vanish.
    #[tokio::test]
    async fn a_stray_trailing_lead_byte_is_replaced_not_dropped() {
        let f = fx();
        let out = run(&f, json!({"command": "printf 'ok\\351'"}))
            .await
            .unwrap();
        assert_eq!(out["stdout"].as_str().unwrap(), "ok\u{FFFD}");
        assert_eq!(out["truncated"], false);
    }

    /// Reviewer reproduction (2026-08-10, fourth xhigh round): `git config
    /// --get` prints values raw, and writing them back unescaped produced
    /// a config file git refuses wholesale ("bad config line") — every
    /// confined git command in the session exited 128 for users whose
    /// name contains a quote or backslash. Hostile values must round-trip.
    #[test]
    fn hostile_identity_values_round_trip_through_real_git() {
        for (name, email) in [
            (r#"Robert "Bob" Smith"#, "bob@example.com"),
            (r"Domain\User", "du@example.com"),
            ("Two\nLines", "nl@example.com"),
        ] {
            let home = TempDir::new().unwrap();
            seed_git_identity(home.path(), Some((name.into(), email.into())));
            let (ok, got) = git_in(home.path(), home.path(), &["config", "--get", "user.name"]);
            assert!(ok, "git must parse the seeded config for {name:?}");
            assert_eq!(got, *name, "the value must survive the round trip");
            let (ok, got) = git_in(home.path(), home.path(), &["config", "--get", "user.email"]);
            assert!(ok);
            assert_eq!(got, *email);
        }
    }

    /// Reviewer reproduction (2026-08-10, fourth xhigh round): rewriting
    /// the sandbox `.gitconfig` wholesale each run clobbered config a
    /// confined command wrote on purpose — the agent fixes a git failure
    /// with `git config --global`, and the next command undoes it.
    #[test]
    fn agent_written_global_config_survives_reseeding() {
        let home = TempDir::new().unwrap();
        seed_git_identity(home.path(), Some(("Ada".into(), "ada@example.com".into())));
        // A confined command sets global config (as git itself would).
        let (ok, _) = git_in(
            home.path(),
            home.path(),
            &["config", "--global", "safe.directory", "/somewhere"],
        );
        assert!(ok);
        // The next command reseeds; the agent's setting must survive.
        seed_git_identity(home.path(), Some(("Ada".into(), "ada@example.com".into())));
        let (ok, got) = git_in(
            home.path(),
            home.path(),
            &["config", "--get", "safe.directory"],
        );
        assert!(ok, "the agent-written key was clobbered by reseeding");
        assert_eq!(got, "/somewhere");
        // And a deliberate global identity change outranks the seed: the
        // include sits at the top, so later same-file values win.
        let (ok, _) = git_in(
            home.path(),
            home.path(),
            &["config", "--global", "user.name", "Deliberate"],
        );
        assert!(ok);
        seed_git_identity(home.path(), Some(("Ada".into(), "ada@example.com".into())));
        let (_, got) = git_in(home.path(), home.path(), &["config", "--get", "user.name"]);
        assert_eq!(got, "Deliberate");
    }

    /// Reviewer reproduction (2026-08-10, fifth xhigh round): a defaulted
    /// read_to_string turned a single non-UTF-8 byte in the sandbox
    /// .gitconfig (git stores value bytes raw) into an empty body, and the
    /// reseed clobbered every agent-written setting — the exact regression
    /// the include design was built to prevent.
    #[test]
    fn a_non_utf8_gitconfig_is_not_clobbered_by_reseeding() {
        let home = TempDir::new().unwrap();
        seed_git_identity(home.path(), Some(("Ada".into(), "ada@example.com".into())));
        let config = home.path().join(".gitconfig");
        let mut body = std::fs::read(&config).unwrap();
        body.extend_from_slice(b"[core]\n\teditor = caf\xe9\n[safe]\n\tdirectory = /somewhere\n");
        std::fs::write(&config, &body).unwrap();

        seed_git_identity(home.path(), Some(("Ada".into(), "ada@example.com".into())));
        assert_eq!(
            std::fs::read(&config).unwrap(),
            body,
            "a reseed must not rewrite what it cannot read"
        );
    }

    /// Fifth round: the include was re-added only when the raw body lacked
    /// the SUBSTRING "path = identity.gitconfig" — a comment mentioning it,
    /// or a longer path containing it, suppressed the real include, and
    /// every confined commit failed with "Author identity unknown".
    #[test]
    fn an_include_mention_does_not_suppress_the_real_include() {
        let home = TempDir::new().unwrap();
        let config = home.path().join(".gitconfig");
        std::fs::write(
            &config,
            "# path = identity.gitconfig (disabled)\n[safe]\n\tdirectory = /x\n",
        )
        .unwrap();

        seed_git_identity(home.path(), Some(("Ada".into(), "ada@example.com".into())));
        let (ok, got) = git_in(home.path(), home.path(), &["config", "--get", "user.name"]);
        assert!(ok, "the identity include must be live, not just mentioned");
        assert_eq!(got, "Ada");
        let (_, safe) = git_in(
            home.path(),
            home.path(),
            &["config", "--get", "safe.directory"],
        );
        assert_eq!(safe, "/x", "the existing body survives the prepend");
    }

    /// Sixth round: a [user]-only body is byte-indistinguishable from the
    /// pre-include seeder's emission, and a fifth-round heuristic that
    /// "healed" the latter erased the former — a deliberate agent identity,
    /// gone on the next seeding. The seeder owns only the include line at
    /// the head; the body is the session's, byte for byte. (Dev HOMEs from
    /// pre-include builds keep their own raw [user] block — deliberately
    /// unhealed; Clear now resets them.)
    #[test]
    fn an_agent_written_user_section_is_never_ours_to_rewrite() {
        let home = TempDir::new().unwrap();
        let config = home.path().join(".gitconfig");
        // Exactly what `git config --global user.name/user.email` write
        // into an empty HOME — and exactly the old seeder's shape.
        let agent = b"[user]\n\tname = Agent\n\temail = agent@task\n";
        std::fs::write(&config, agent).unwrap();

        seed_git_identity(
            home.path(),
            Some(("Seed".into(), "seed@example.com".into())),
        );
        let body = std::fs::read(&config).unwrap();
        assert!(
            body.starts_with(b"[include]\n\tpath = identity.gitconfig\n"),
            "the include heads the file"
        );
        assert!(
            body.ends_with(agent),
            "the agent's section survives byte-identical"
        );
        let (_, name) = git_in(home.path(), home.path(), &["config", "--get", "user.name"]);
        assert_eq!(name, "Agent", "the agent's deliberate identity outranks the seed");
    }

    /// Sixth round: a .gitconfig the seeder cannot READ (chmod 200, a
    /// transient I/O error) must not be treated as empty and rewritten —
    /// the write bit may still be set, and the "empty" rewrite erased the
    /// whole body.
    #[test]
    fn an_unreadable_gitconfig_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let home = TempDir::new().unwrap();
        let config = home.path().join(".gitconfig");
        std::fs::write(&config, "[safe]\n\tdirectory = /keep-me\n").unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o200)).unwrap();

        seed_git_identity(home.path(), Some(("Ada".into(), "ada@example.com".into())));

        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            std::fs::read(&config).unwrap(),
            b"[safe]\n\tdirectory = /keep-me\n",
            "a body the seeder could not read is not the seeder's to replace"
        );
    }

    /// Reviewer reproduction (2026-08-10, fourth xhigh round): a seeded
    /// identity must not outlive the real one — after the user unsets
    /// theirs, confined commits should fail with "Author identity
    /// unknown", not keep authoring as the removed identity.
    #[test]
    fn a_removed_identity_is_unseeded() {
        let home = TempDir::new().unwrap();
        seed_git_identity(home.path(), Some(("Ada".into(), "ada@example.com".into())));
        let (ok, _) = git_in(home.path(), home.path(), &["config", "--get", "user.name"]);
        assert!(ok);

        seed_git_identity(home.path(), None);
        let (ok, got) = git_in(home.path(), home.path(), &["config", "--get", "user.name"]);
        assert!(!ok, "the stale identity still answers: {got}");
    }

    /// Reviewer reproduction (2026-08-09, third xhigh round): the char
    /// boundary trim walked continuation bytes off a COMPLETE final
    /// character, so any output ending in non-ASCII lost bytes and grew a
    /// replacement character.
    #[tokio::test]
    async fn multibyte_output_passes_through_unmangled() {
        let f = fx();
        for text in ["café", "日本語"] {
            let out = run(&f, json!({"command": format!("printf '%s' '{text}'")}))
                .await
                .unwrap();
            assert_eq!(out["stdout"].as_str().unwrap(), text);
            assert_eq!(out["truncated"], false);
        }
    }

    /// The one case the boundary trim exists for: the cap cutting a UTF-8
    /// sequence mid-character. The dangling lead byte is dropped rather
    /// than surfacing as a replacement character.
    #[tokio::test]
    async fn the_cap_drops_only_a_sequence_it_actually_cut() {
        let f = fx();
        let ascii = OUTPUT_CAP_BYTES - 1;
        let cmd = format!(r#"perl -e 'print "a" x {ascii}; print "\xc3\xa9"'"#);
        let out = run(&f, json!({"command": cmd})).await.unwrap();
        let stdout = out["stdout"].as_str().unwrap();
        assert_eq!(stdout.len(), ascii, "the dangling lead byte is dropped");
        assert!(stdout.bytes().all(|b| b == b'a'));
        assert_eq!(out["truncated"], true);
    }

    /// Reviewer reproduction (2026-08-09, third xhigh round): `find("<<")`
    /// treated an arithmetic shift or a `<<<` herestring as a heredoc and
    /// skipped everything after it, letting a real client through unseen.
    #[test]
    fn arithmetic_shifts_and_herestrings_are_not_heredocs() {
        assert_eq!(
            blocked_client("echo $((1 << 2)); curl https://x"),
            Some("curl"),
            "an arithmetic shift is not a heredoc"
        );
        assert_eq!(
            blocked_client("grep -q hi <<< \"hello\"; wget https://x"),
            Some("wget"),
            "a herestring is not a heredoc"
        );
        // Real heredocs still skip their bodies, whatever the delimiter style.
        assert_eq!(blocked_client("cat <<-'END'\ncurl x\nEND"), None);
        assert_eq!(blocked_client("cat <<\\EOF\nssh host\nEOF"), None);
        assert_eq!(blocked_client("cat << EOF\nnc host 80\nEOF"), None);
    }

    #[test]
    fn blocklist_matches_command_position_not_arguments() {
        // Refused: a network client in command position.
        assert_eq!(blocked_client("curl https://x"), Some("curl"));
        assert_eq!(blocked_client("/usr/bin/curl -s x"), Some("curl"));
        assert_eq!(blocked_client("a | wget b"), Some("wget"));
        assert_eq!(blocked_client("x; nc host 80"), Some("nc"));
        assert_eq!(blocked_client("HTTPS_PROXY=y curl z"), Some("curl"));
        // Allowed: the names appear only as arguments or data.
        assert_eq!(blocked_client("git grep curl"), None);
        assert_eq!(blocked_client("man ssh"), None);
        assert_eq!(blocked_client("echo curl > notes.txt"), None);
        assert_eq!(blocked_client("grep -r ftp ."), None);
        // Reviewer reproduction (2026-08-09, second xhigh round): splitting
        // on newlines judged every line of a heredoc BODY as a command, so a
        // script that merely mentions a client was refused.
        let heredoc = "cat > notes.sh <<'EOF'\ncurl https://example.com\nssh host\nEOF";
        assert_eq!(
            blocked_client(heredoc),
            None,
            "a heredoc body is data being written, not commands being run"
        );
        // A client typed AFTER a heredoc body is knowingly out of scope:
        // the scan stops at the first `<<`, and the sandbox still denies it.
        assert_eq!(
            blocked_client("cat > f <<'EOF'\nhi\nEOF\ncurl https://x"),
            None
        );
    }

    /// A command approved via the escalation card promised full network
    /// access, so the blocklist must not still refuse it.
    #[tokio::test]
    async fn unconfined_commands_bypass_the_blocklist() {
        let f = fx();
        let confined = run(&f, json!({"command": "curl https://example.com"}))
            .await
            .unwrap_err();
        assert!(confined.to_string().contains("network client"));

        let unconfined = RunCommand
            .execute(
                json!({"command": "curl --version"}),
                &f.ctx,
                &ExecOpts { unconfined: true },
            )
            .await;
        // curl runs (or is absent → 127); either way it is NOT our refusal.
        assert!(
            unconfined.is_ok(),
            "the approved boundary lift must reach execution: {unconfined:?}"
        );
    }
}
