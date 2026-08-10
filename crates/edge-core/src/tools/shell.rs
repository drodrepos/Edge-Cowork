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
    command
        .split(|c: char| matches!(c, ';' | '\n' | '|' | '&' | '(' | '`'))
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
            .env("HOME", &ctx.tmp_dir)
            .env("LANG", "en_US.UTF-8")
            .env("TMPDIR", &ctx.tmp_dir)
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
        let out_task = tokio::spawn(read_capped(child.stdout.take()));
        let err_task = tokio::spawn(read_capped(child.stderr.take()));

        let waited =
            tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), child.wait()).await;

        // Kill the whole group regardless of outcome: on timeout this ends a
        // runaway tree; on success it reaps any background grandchild still
        // holding a pipe, which otherwise stalls the readers to EOF forever.
        if let Some(pgid) = pgid {
            // SAFETY: killpg on the group this command created; SIGKILL.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
        let _ = child.wait().await;
        let (stdout, out_trunc) = out_task.await.unwrap_or_default();
        let (stderr, err_trunc) = err_task.await.unwrap_or_default();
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

/// Read a child stream into a capped buffer. Independent of the wait, so a
/// grandchild holding the pipe open cannot make it hang — the group kill on
/// completion closes the pipe and lets this reach EOF.
async fn read_capped<R: tokio::io::AsyncRead + Unpin>(stream: Option<R>) -> (String, bool) {
    use tokio::io::AsyncReadExt;
    let Some(mut s) = stream else {
        return (String::new(), false);
    };
    let mut buf = vec![0u8; OUTPUT_CAP_BYTES + 1];
    let mut filled = 0;
    while filled < buf.len() {
        match s.read(&mut buf[filled..]).await {
            Ok(0) | Err(_) => break,
            Ok(n) => filled += n,
        }
    }
    let truncated = filled > OUTPUT_CAP_BYTES;
    if truncated {
        let mut sink = [0u8; 8192];
        while matches!(s.read(&mut sink).await, Ok(n) if n > 0) {}
    }
    // Truncate at a char boundary so the cap never splits a UTF-8 sequence.
    let mut end = filled.min(OUTPUT_CAP_BYTES);
    while end > 0 && (buf[end] & 0xC0) == 0x80 {
        end -= 1;
    }
    buf.truncate(end);
    (String::from_utf8_lossy(&buf).into_owned(), truncated)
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

    /// Reviewer reproduction (2026-08-09): the timeout SIGKILLed only the
    /// shell, so a grandchild it forked survived. Killing the process group
    /// stops the whole tree — the delayed marker is never written.
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let f = fx();
        let marker = f.grant.path().join("survivor.txt");
        // A grandchild that would write the marker two seconds out; the
        // shell backgrounds it and exits, but the group kill reaps it.
        let cmd = format!(
            "(sleep 2 && echo x > '{}') & echo started",
            marker.display()
        );
        let out = run(&f, json!({"command": cmd, "timeout_secs": 1}))
            .await
            .unwrap();
        // Not a timeout for the tool (sh exits fast), but the backgrounded
        // grandchild must not outlive the run.
        assert_eq!(out["stdout"].as_str().unwrap().trim(), "started");
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert!(
            !marker.exists(),
            "a backgrounded grandchild survived the group kill"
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
