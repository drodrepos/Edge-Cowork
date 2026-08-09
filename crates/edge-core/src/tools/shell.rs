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

/// The first blocklisted program named anywhere in the command line,
/// judged by token basename so `/usr/bin/curl` doesn't slip past.
fn blocked_client(command: &str) -> Option<&'static str> {
    command
        .split(|c: char| c.is_whitespace() || c == ';' || c == '|' || c == '&' || c == '(')
        .filter_map(|tok| tok.rsplit('/').next())
        .find_map(|base| NETWORK_CLIENTS.iter().find(|n| **n == base).copied())
}

fn home_dir() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/var/empty"))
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
        match seatbelt::build_profile(ctx.guard.roots(), &ctx.tmp_dir, &home_dir()) {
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
        if let Some(name) = blocked_client(command) {
            return Err(ToolError::Failed(format!(
                "'{name}' is a network client, and commands here run offline. If remote content is needed, ask the user to fetch it or provide the file."
            )));
        }
        let cwd = Self::resolve_cwd(&args, ctx)?;
        let timeout_secs = opt_u64(&args, "timeout_secs")
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        let home = home_dir();

        let mut cmd = if opts.unconfined {
            // Only reachable through an approved escalation card — the
            // boundary lift is the user's explicit, per-command decision.
            let mut c = tokio::process::Command::new("/bin/sh");
            c.arg("-c").arg(command);
            c
        } else {
            let confinement = seatbelt::build_profile(ctx.guard.roots(), &ctx.tmp_dir, &home)
                .map_err(|e| ToolError::Failed(format!("confinement unavailable: {e}")))?;
            let mut c = tokio::process::Command::new("/usr/bin/sandbox-exec");
            c.arg("-p")
                .arg(&confinement.profile)
                .arg("/bin/sh")
                .arg("-c")
                .arg(command);
            c
        };
        cmd.current_dir(&cwd)
            .env_clear()
            .env(
                "PATH",
                "/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin:/opt/homebrew/bin",
            )
            .env("HOME", &home)
            .env("LANG", "en_US.UTF-8")
            .env("TMPDIR", &ctx.tmp_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| ToolError::Failed(format!("could not start the command: {e}")))?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        async fn read_capped(stream: Option<impl tokio::io::AsyncRead + Unpin>) -> (String, bool) {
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
            // Keep draining so the child never blocks on a full pipe.
            if truncated {
                let mut sink = [0u8; 8192];
                while matches!(s.read(&mut sink).await, Ok(n) if n > 0) {}
            }
            buf.truncate(filled.min(OUTPUT_CAP_BYTES));
            (String::from_utf8_lossy(&buf).into_owned(), truncated)
        }

        let run = async {
            let (out, err, status) =
                tokio::join!(read_capped(stdout), read_capped(stderr), child.wait());
            (out, err, status)
        };
        match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), run).await {
            Ok(((stdout, out_trunc), (stderr, err_trunc), status)) => {
                let status = status.map_err(|e| {
                    ToolError::Failed(format!("could not wait for the command: {e}"))
                })?;
                // A profile the compiler refuses at run time must fail
                // loudly, never fall back to unconfined.
                if !opts.unconfined && !status.success() && stderr.contains("sandbox-exec:") {
                    return Err(ToolError::Failed(format!(
                        "confinement failed and the command was not run: {}",
                        stderr.trim()
                    )));
                }
                Ok(json!({
                    "exit_code": status.code(),
                    "stdout": stdout,
                    "stderr": stderr,
                    "truncated": out_trunc || err_trunc,
                    "timed_out": false,
                    "cwd": cwd.to_string_lossy(),
                }))
            }
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                Ok(json!({
                    "exit_code": null,
                    "stdout": "",
                    "stderr": "",
                    "truncated": false,
                    "timed_out": true,
                    "error": format!("killed after the {timeout_secs}s timeout"),
                    "cwd": cwd.to_string_lossy(),
                }))
            }
        }
    }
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
}
