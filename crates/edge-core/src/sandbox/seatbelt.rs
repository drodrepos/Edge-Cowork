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

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The classic top-level symlinks into `/private`. A path spelled `/var/…`
/// or `/tmp/…` needs `readlink` (metadata) on the symlink itself to resolve
/// to its `/private` target; without these, a grant or TMPDIR reached
/// through one is silently denied. Allowing readlink on a public shim leaks
/// nothing — it is not a stat of any user file.
const SYSTEM_SYMLINKS: &[&str] = &["/etc", "/tmp", "/var"];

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

/// Directory ancestors of `path` between it and the root — the dirs whose
/// lookup permission a command needs to resolve *to* `path`, and nothing
/// below them.
fn ancestor_dirs(path: &Path) -> impl Iterator<Item = &Path> {
    path.ancestors()
        .skip(1)
        .take_while(|p| *p != Path::new("/") && !p.as_os_str().is_empty())
}

/// Build the profile for one command run: `roots` are the session's granted
/// folders (canonical), `tmp_dir` the app-owned per-session TMPDIR.
pub fn build_profile(roots: &[PathBuf], tmp_dir: &Path) -> Result<Confinement, SeatbeltError> {
    // Seatbelt matches canonical vnode paths: a profile listing
    // `/var/folders/…` (the symlinked spelling) never matches the real
    // `/private/var/folders/…`, silently denying the very dirs it names.
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let roots: Vec<PathBuf> = roots.iter().map(|r| canon(r)).collect();
    let roots = &roots[..];
    let tmp_dir = &canon(tmp_dir);
    let mut p = String::from(
        "(version 1)\n\
         (deny default)\n\
         (deny network*)\n\
         (allow process-fork)\n\
         (allow process-exec*)\n\
         (allow sysctl-read)\n\
         (allow signal (target children))\n",
    );

    // Metadata (stat/lookup) only on the ancestor dirs of the paths this
    // command may reach — enough to resolve *to* the grants, tmp, and
    // system trees, but not the whole disk: a global file-read-metadata let
    // a confined command stat any file on the machine, leaking existence,
    // size, and layout the card promised stayed inside the grants.
    let mut metadata: BTreeSet<&Path> = BTreeSet::new();
    metadata.extend(ancestor_dirs(tmp_dir));
    for root in roots {
        metadata.extend(ancestor_dirs(root));
    }
    // The system subtrees need their ancestors too: without `/opt`, a
    // Homebrew interpreter cannot even realpath its own bindir and dies
    // before running a line ("realpath: /opt/homebrew/bin/: Operation not
    // permitted"). Same for `/Library` and `/private`.
    for sub in SYSTEM_READ_SUBPATHS {
        metadata.extend(ancestor_dirs(Path::new(sub)));
    }
    p.push_str("(allow file-read-metadata\n");
    for sym in SYSTEM_SYMLINKS {
        p.push_str(&format!("  (literal {})\n", sbpl_string(Path::new(sym))?));
    }
    for dir in &metadata {
        p.push_str(&format!("  (literal {})\n", sbpl_string(dir)?));
    }
    p.push_str(")\n");

    p.push_str("(allow file-read*\n");
    // libSystem's boot (`ignition`) reads the root directory itself and
    // aborts the process without it — found by bisection, invisible in any
    // documentation. A literal exposes only root-level names, not contents.
    p.push_str("  (literal \"/\")\n");
    for sub in SYSTEM_READ_SUBPATHS {
        p.push_str(&format!("  (subpath {})\n", sbpl_string(Path::new(sub))?));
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
        )
        .unwrap();
        assert!(c.profile.starts_with("(version 1)\n(deny default)\n"));
        assert!(c.profile.contains("(deny network*)"));
        assert!(c.profile.contains("(subpath \"/private/tmp/grant-a\")"));
        // No home credential file is exposed; the card's promise is literal.
        assert!(!c.profile.contains(".gitconfig"));
        // Metadata is scoped to ancestor dirs, never filesystem-global.
        assert!(!c.profile.contains("(allow file-read-metadata)"));
        assert!(c.profile.contains("(literal \"/private/tmp\")"));
        // The grant appears in the read and write stanzas, not in metadata
        // (a literal ancestor would expose its siblings).
        assert_eq!(c.profile.matches("\"/private/tmp/grant-a\"").count(), 2);
    }

    #[test]
    fn unquotable_paths_are_refused_not_escaped() {
        for bad in [r#"/tmp/he"llo"#, r"/tmp/back\slash", "/tmp/ctl\x07char"] {
            let err = build_profile(&[PathBuf::from(bad)], Path::new("/tmp/app-tmp")).unwrap_err();
            assert!(matches!(err, SeatbeltError::UnquotablePath(_)), "{bad}");
        }
    }

    #[tokio::test]
    async fn preflight_accepts_a_real_profile_and_refuses_a_broken_one() {
        let grant = TempDir::new().unwrap();
        let tmp = TempDir::new().unwrap();
        let good = build_profile(&[grant.path().to_path_buf()], tmp.path()).unwrap();
        preflight(&good).await.expect("a real profile compiles");

        let broken = Confinement {
            profile: "(version 1)\n(this is not sbpl".into(),
        };
        let err = preflight(&broken).await.unwrap_err();
        assert!(err.contains("refused"), "got: {err}");
    }
}
