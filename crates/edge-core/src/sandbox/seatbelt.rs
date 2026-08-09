//! Per-command Seatbelt confinement for the shell tool.
//!
//! Every approved command runs under a `sandbox-exec` profile generated
//! here: deny-by-default, reads limited to the granted folders, the app's
//! tmp dir, system paths, and a curated read-only allowlist — deliberately
//! narrower than the read-anywhere shape peer products use, so the card's
//! one-line promise ("can read and change files only in ‹folder›, no
//! network") is literally true. Writes are limited to the granted folders
//! and the tmp dir. Network is denied outright.
//!
//! Fail closed: a path this module cannot safely quote, or a profile that
//! does not compile, must never produce an unconfined run — the caller
//! routes those to the escalation card instead.
//!
//! `sandbox-exec` is deprecated-but-functional; the profiles get a
//! regression pass on every macOS release (plan: deprecated-API duty).

use std::path::{Path, PathBuf};

/// Read-only files legitimate tools commonly need. Deliberately short;
/// growth requires a reason, not a convenience.
const READ_ONLY_HOME_FILES: &[&str] = &[".gitconfig"];

/// System subtrees needed to load and run ordinary binaries.
const SYSTEM_READ_SUBPATHS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/System",
    "/Library/Frameworks",
    "/Library/Apple",
    "/private/etc",
    "/private/var/db",
    "/private/var/select",
    "/opt/homebrew",
    "/dev",
];

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum SeatbeltError {
    #[error("a sandbox path cannot be safely quoted: {0}")]
    UnquotablePath(String),
}

/// The generated profile plus everything needed to launch under it.
#[derive(Debug, Clone, PartialEq)]
pub struct Confinement {
    pub profile: String,
}

/// Escape a path into an SBPL string literal. SBPL strings are
/// double-quoted; a path containing a double quote or backslash is refused
/// outright rather than escaped — Apple's parser has its own ideas about
/// escapes, and a mis-quote here widens the sandbox. Control characters are
/// refused for the same reason.
fn sbpl_string(path: &Path) -> Result<String, SeatbeltError> {
    let s = path.to_string_lossy();
    if s.contains(['"', '\\']) || s.chars().any(|c| c.is_control()) {
        return Err(SeatbeltError::UnquotablePath(s.into_owned()));
    }
    Ok(format!("\"{s}\""))
}

/// Build the profile for one command run: `roots` are the session's granted
/// folders (canonical), `tmp_dir` the app-owned TMPDIR, `home` the user's
/// home (for the read-only allowlist).
pub fn build_profile(
    roots: &[PathBuf],
    tmp_dir: &Path,
    home: &Path,
) -> Result<Confinement, SeatbeltError> {
    // Seatbelt matches canonical vnode paths: a profile listing
    // `/var/folders/…` (the symlinked spelling) never matches the real
    // `/private/var/folders/…`, silently denying the very dirs it names.
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let roots: Vec<PathBuf> = roots.iter().map(|r| canon(r)).collect();
    let roots = &roots[..];
    let tmp_dir = &canon(tmp_dir);
    let home = &canon(home);
    let mut p = String::from(
        "(version 1)\n\
         (deny default)\n\
         (deny network*)\n\
         (allow process-fork)\n\
         (allow process-exec*)\n\
         (allow sysctl-read)\n\
         (allow signal (target children))\n\
         ; Path resolution: stat on ancestors of allowed paths.\n\
         (allow file-read-metadata)\n",
    );

    p.push_str("(allow file-read*\n");
    // libSystem's boot (`ignition`) reads the root directory itself and
    // aborts the process without it — found by bisection, invisible in any
    // documentation. A literal exposes only root-level names, not contents.
    p.push_str("  (literal \"/\")\n");
    for sub in SYSTEM_READ_SUBPATHS {
        p.push_str(&format!("  (subpath {})\n", sbpl_string(Path::new(sub))?));
    }
    for file in READ_ONLY_HOME_FILES {
        p.push_str(&format!("  (literal {})\n", sbpl_string(&home.join(file))?));
    }
    p.push_str(&format!("  (subpath {})\n", sbpl_string(tmp_dir)?));
    for root in roots {
        p.push_str(&format!("  (subpath {})\n", sbpl_string(root)?));
    }
    p.push_str(")\n");

    p.push_str("(allow file-write*\n");
    p.push_str(&format!("  (subpath {})\n", sbpl_string(tmp_dir)?));
    for root in roots {
        p.push_str(&format!("  (subpath {})\n", sbpl_string(root)?));
    }
    p.push_str("  (literal \"/dev/null\")\n");
    p.push_str("  (literal \"/dev/stdout\")\n");
    p.push_str("  (literal \"/dev/stderr\")\n");
    p.push_str(")\n");

    Ok(Confinement { profile: p })
}

/// Verify the profile actually compiles by running the cheapest possible
/// command under it. This is what lets a broken profile surface on the
/// card (escalation) instead of after approval.
pub async fn preflight(confinement: &Confinement) -> Result<(), String> {
    let out = tokio::process::Command::new("/usr/bin/sandbox-exec")
        .arg("-p")
        .arg(&confinement.profile)
        .arg("/usr/bin/true")
        .output()
        .await
        .map_err(|e| format!("sandbox-exec could not start: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "the confinement profile was refused: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn profile_lists_grants_for_read_and_write_and_denies_network() {
        let c = build_profile(
            &[PathBuf::from("/private/tmp/grant-a")],
            Path::new("/private/tmp/app-tmp"),
            Path::new("/Users/someone"),
        )
        .unwrap();
        assert!(c.profile.starts_with("(version 1)\n(deny default)\n"));
        assert!(c.profile.contains("(deny network*)"));
        assert!(c.profile.contains("(subpath \"/private/tmp/grant-a\")"));
        assert!(
            c.profile
                .contains("(literal \"/Users/someone/.gitconfig\")")
        );
        // The grant appears in both the read and the write stanza.
        assert_eq!(c.profile.matches("/private/tmp/grant-a").count(), 2);
    }

    #[test]
    fn unquotable_paths_are_refused_not_escaped() {
        for bad in [r#"/tmp/he"llo"#, r"/tmp/back\slash", "/tmp/ctl\x07char"] {
            let err = build_profile(
                &[PathBuf::from(bad)],
                Path::new("/tmp/app-tmp"),
                Path::new("/Users/someone"),
            )
            .unwrap_err();
            assert!(matches!(err, SeatbeltError::UnquotablePath(_)), "{bad}");
        }
    }

    #[tokio::test]
    async fn preflight_accepts_a_real_profile_and_refuses_a_broken_one() {
        let grant = TempDir::new().unwrap();
        let tmp = TempDir::new().unwrap();
        let good = build_profile(
            &[grant.path().to_path_buf()],
            tmp.path(),
            Path::new("/Users/nobody"),
        )
        .unwrap();
        preflight(&good).await.expect("a real profile compiles");

        let broken = Confinement {
            profile: "(version 1)\n(this is not sbpl".into(),
        };
        let err = preflight(&broken).await.unwrap_err();
        assert!(err.contains("refused"), "got: {err}");
    }
}
