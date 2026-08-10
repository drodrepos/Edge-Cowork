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
    let command = match command.find("<<") {
        Some(at) => &command[..at],
        None => command,
    };
    command
        .split([';', '\n', '|', '&', '(', '`'])
        .filter_map(command_basename)
        .find_map(|base| NETWORK_CLIENTS.iter().find(|n| **n == base).copied())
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
/// handed to commands as environment.
///
/// `~/.gitconfig` deliberately stays unreadable to confined commands: it
/// routinely carries credentials (url-insteadOf rewrites with tokens, helper
/// config), and the approval card promises reads stay inside the working
/// folders. But a repo is unusable without an identity — `git commit` fails
/// outright — so the two facts the agent legitimately needs travel by
/// themselves, leaving everything else in that file unreachable.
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
            description: "Run a shell command inside the working folders. Every command needs the user's approval. Commands run offline (no network) and can only read and write within the working folders and their own temp dir. Output is capped; long-running commands time out.".into(),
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
        if let Some((name, email)) = git_identity() {
            std_cmd
                .env("GIT_AUTHOR_NAME", &name)
                .env("GIT_AUTHOR_EMAIL", &email)
                .env("GIT_COMMITTER_NAME", &name)
                .env("GIT_COMMITTER_EMAIL", &email);
        }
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

        let waited =
            tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), child.wait()).await;

        // Kill ONLY on timeout, and only here — while the leader is still
        // alive, so the group id is certainly still ours. (Signalling after
        // `wait` reaped it could land on a recycled group.) On the success
        // path nothing is signalled: a command whose whole purpose was to
        // leave something running must not have it killed on the way out.
        if waited.is_err()
            && let Some(pgid) = pgid
        {
            // SAFETY: killpg on the group this command created; SIGKILL.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
            let _ = child.wait().await;
        }

        // A descendant that escaped the group (anything calling setsid) can
        // hold the pipe open after the command itself is done. Waiting for
        // EOF would hang the session forever, so give the readers a brief
        // grace period and then take what they have.
        let (stdout, out_trunc) = collect_stream(&mut out_task, &out_buf).await;
        let (stderr, err_trunc) = collect_stream(&mut err_task, &err_buf).await;
        let truncated = out_trunc || err_trunc;

        match waited {
            Ok(Ok(status)) => Ok(json!({
                "exit_code": status.code(),
                "stdout": stdout,
                "stderr": stderr,
                "truncated": truncated,
                "timed_out": false,
                "cwd": cwd.to_string_lossy(),
            })),
            Ok(Err(e)) => Err(ToolError::Failed(format!(
                "could not wait for the command: {e}"
            ))),
            // Timed out — still return whatever the command managed to print.
            Err(_) => Ok(json!({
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
    if tokio::time::timeout(READER_GRACE, &mut *task)
        .await
        .is_err()
    {
        task.abort();
    }
    let held = sink.lock().expect("captured stream poisoned");
    // Truncate at a char boundary so the cap never splits a UTF-8 sequence.
    let mut end = held.bytes.len();
    while end > 0 && (held.bytes[end - 1] & 0xC0) == 0x80 {
        end -= 1;
    }
    (
        String::from_utf8_lossy(&held.bytes[..end]).into_owned(),
        held.truncated,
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
    }

    /// Reviewer reproduction (2026-08-09, second xhigh round): the success
    /// path killed the whole group unconditionally, so a command whose
    /// purpose was to leave something running had it SIGKILLed the instant
    /// the command returned.
    #[tokio::test]
    async fn deliberately_backgrounded_work_survives_a_successful_command() {
        let f = fx();
        let marker = f.grant.path().join("started.txt");
        let cmd = format!(
            "(sleep 1 && echo done > '{}') > /dev/null 2>&1 & echo launched",
            marker.display()
        );
        let out = run(&f, json!({"command": cmd})).await.unwrap();
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["stdout"].as_str().unwrap().trim(), "launched");

        // The background job was the point of the command; it must finish.
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert!(
            marker.exists(),
            "a successful command's deliberate background work was killed"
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

    /// Reviewer reproduction (2026-08-09, second xhigh round): dropping
    /// ~/.gitconfig from the read set (correctly — it can hold tokens) and
    /// repointing HOME left no path at all to the user's git identity, so a
    /// commit inside a granted repo failed with "Author identity unknown".
    /// The identity now travels as environment, so git has a name and email
    /// without the credential file ever being readable.
    #[tokio::test]
    async fn the_command_environment_carries_a_git_identity() {
        if git_identity().is_none() {
            return; // no user identity configured on this machine
        }
        let f = fx();
        let out = run(
            &f,
            json!({"command": "echo \"$GIT_AUTHOR_NAME|$GIT_AUTHOR_EMAIL|$GIT_COMMITTER_NAME\""}),
        )
        .await
        .unwrap();
        let parts: Vec<&str> = out["stdout"].as_str().unwrap().trim().split('|').collect();
        assert!(!parts[0].is_empty(), "GIT_AUTHOR_NAME must be set");
        assert!(parts[1].contains('@'), "GIT_AUTHOR_EMAIL must be set");
        assert_eq!(parts[0], parts[2], "committer mirrors author");

        // And the credential file itself stays unreadable.
        let denied = run(&f, json!({"command": "cat ~/.gitconfig"}))
            .await
            .unwrap();
        assert_ne!(denied["exit_code"], 0, "the gitconfig must not be readable");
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
