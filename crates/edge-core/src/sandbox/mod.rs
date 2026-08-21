//! The filesystem trust boundary.
//!
//! Every path any tool touches goes through [`PathGuard`]. The guard holds
//! the set of user-granted folders (canonicalized at grant time) and refuses
//! anything that resolves outside them — including escapes via `..`, via a
//! symlinked leaf, or via a symlinked intermediate directory.
//!
//! Deletion never unlinks: it goes through [`Trasher`] so items land in the
//! macOS Trash and stay recoverable.

pub mod backup;
pub mod seatbelt;

use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error, PartialEq)]
pub enum SandboxError {
    #[error("path must be absolute (got {0:?})")]
    NotAbsolute(String),
    #[error("path traversal (`..`) is not allowed")]
    ParentTraversal,
    #[error("path is outside the granted folders")]
    OutsideGrants,
    #[error("path could not be resolved: {0}")]
    Unresolvable(String),
}

/// Canonicalized grant roots + resolution rules.
#[derive(Debug, Clone)]
pub struct PathGuard {
    roots: Vec<PathBuf>,
}

impl PathGuard {
    /// Build a guard from granted folders. Each root is canonicalized now so
    /// later prefix comparisons are symlink-stable (e.g. `/var` vs
    /// `/private/var` on macOS).
    pub fn new(roots: impl IntoIterator<Item = PathBuf>) -> std::io::Result<Self> {
        let mut canonical = Vec::new();
        for r in roots {
            canonical.push(fs::canonicalize(&r)?);
        }
        Ok(Self { roots: canonical })
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Resolve a path for reading or writing *content*. Follows symlinks —
    /// so a link pointing outside the grants is refused — and permits paths
    /// that don't exist yet (file/dir creation), as long as every existing
    /// ancestor resolves inside a grant.
    pub fn resolve(&self, raw: &str) -> Result<PathBuf, SandboxError> {
        let (existing, tail) = self.split_existing(raw)?;
        // Canonicalize the deepest existing entry. This follows the leaf
        // symlink if the entry is one, and every intermediate symlink above
        // it. A broken symlink fails here and is refused outright: writing
        // "through" it would create a file at an unvetted target.
        let canon = fs::canonicalize(&existing)
            .map_err(|e| SandboxError::Unresolvable(format!("{}: {e}", existing.display())))?;
        let full = rejoin(canon, &tail);
        self.check_within(&full)?;
        Ok(full)
    }

    /// Resolve a path as a directory *entry* — for delete and move-source,
    /// which must operate on the entry itself (e.g. trash a symlink, not its
    /// target). The parent chain is fully resolved and checked; the leaf is
    /// not followed. The entry must exist.
    pub fn resolve_entry(&self, raw: &str) -> Result<PathBuf, SandboxError> {
        let p = self.pre_check(raw)?;
        if fs::symlink_metadata(p).is_err() {
            return Err(SandboxError::Unresolvable(format!(
                "{raw}: no such file or directory"
            )));
        }
        let parent = p
            .parent()
            .ok_or_else(|| SandboxError::Unresolvable("path has no parent".into()))?;
        let name = p
            .file_name()
            .ok_or_else(|| SandboxError::Unresolvable("path has no file name".into()))?;
        let canon_parent = fs::canonicalize(parent)
            .map_err(|e| SandboxError::Unresolvable(format!("{}: {e}", parent.display())))?;
        let full = canon_parent.join(name);
        self.check_within(&full)?;
        Ok(full)
    }

    /// Shared syntactic checks: absolute, no `~`, no `..`.
    fn pre_check<'a>(&self, raw: &'a str) -> Result<&'a Path, SandboxError> {
        if raw.starts_with('~') {
            return Err(SandboxError::NotAbsolute(raw.to_string()));
        }
        let p = Path::new(raw);
        if !p.is_absolute() {
            return Err(SandboxError::NotAbsolute(raw.to_string()));
        }
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(SandboxError::ParentTraversal);
        }
        Ok(p)
    }

    /// Walk up from `raw` to the deepest component that exists as a
    /// directory entry (via `symlink_metadata`, so broken symlinks count as
    /// existing and are handled by the caller), collecting the non-existent
    /// tail segments.
    fn split_existing(&self, raw: &str) -> Result<(PathBuf, Vec<OsString>), SandboxError> {
        let p = self.pre_check(raw)?;
        let mut existing: &Path = p;
        let mut tail: Vec<OsString> = Vec::new();
        loop {
            if fs::symlink_metadata(existing).is_ok() {
                return Ok((existing.to_path_buf(), tail));
            }
            let name = existing
                .file_name()
                .ok_or(SandboxError::OutsideGrants)?
                .to_os_string();
            tail.push(name);
            existing = existing.parent().ok_or(SandboxError::OutsideGrants)?;
        }
    }

    fn check_within(&self, full: &Path) -> Result<(), SandboxError> {
        if self.roots.iter().any(|r| full.starts_with(r)) {
            Ok(())
        } else {
            Err(SandboxError::OutsideGrants)
        }
    }
}

fn rejoin(mut base: PathBuf, tail: &[OsString]) -> PathBuf {
    for seg in tail.iter().rev() {
        base.push(seg);
    }
    base
}

/// Deletion backend. Production uses the OS Trash; tests inject a mock so
/// they never touch the real Trash.
pub trait Trasher: Send + Sync {
    fn trash(&self, path: &Path) -> Result<(), String>;
}

/// Moves items to the macOS Trash (recoverable by design — the engine has no
/// permanent-delete capability).
///
/// Uses `NSFileManager`'s own trash call, NOT the `trash` crate's default.
/// The default runs `osascript` telling *Finder* to do the move, which
/// makes macOS ask the user to let the app control Finder — a permission
/// prompt at the first deletion, out of nowhere, and exactly the Finder
/// involvement this product rules out (found in the first manual run of
/// the delete flow, 2026-08-20: the dev build prompted "Terminal wants
/// access to control Finder"). The cost of the file-manager method is
/// cosmetic: no Finder sound, and on some macOS versions Finder's "Put
/// Back" item is missing for these entries — they are still in the Trash
/// and can be dragged out.
pub struct SystemTrasher;

impl Trasher for SystemTrasher {
    #[cfg(target_os = "macos")]
    fn trash(&self, path: &Path) -> Result<(), String> {
        use trash::TrashContext;
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        let mut ctx = TrashContext::default();
        ctx.set_delete_method(DeleteMethod::NsFileManager);
        ctx.delete(path).map_err(|e| e.to_string())
    }

    /// Other platforms keep the crate's default; the product ships on
    /// macOS, this only keeps the crate compiling elsewhere.
    #[cfg(not(target_os = "macos"))]
    fn trash(&self, path: &Path) -> Result<(), String> {
        trash::delete(path).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
pub mod testutil {
    use super::*;
    use std::sync::Mutex;

    /// Test double: renames "trashed" items into a graveyard dir and records
    /// what was trashed.
    pub struct MockTrasher {
        pub graveyard: PathBuf,
        pub trashed: Mutex<Vec<PathBuf>>,
    }

    impl MockTrasher {
        pub fn new(graveyard: PathBuf) -> Self {
            Self {
                graveyard,
                trashed: Mutex::new(Vec::new()),
            }
        }
    }

    impl Trasher for MockTrasher {
        fn trash(&self, path: &Path) -> Result<(), String> {
            let dest = self.graveyard.join(path.file_name().ok_or("no file name")?);
            fs::rename(path, &dest).map_err(|e| e.to_string())?;
            self.trashed.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    struct Fixture {
        grant: TempDir,
        outside: TempDir,
        guard: PathGuard,
    }

    fn fixture() -> Fixture {
        let grant = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let guard = PathGuard::new([grant.path().to_path_buf()]).unwrap();
        Fixture {
            grant,
            outside,
            guard,
        }
    }

    fn p(dir: &TempDir, rel: &str) -> String {
        dir.path().join(rel).to_string_lossy().into_owned()
    }

    #[test]
    fn existing_file_inside_grant_resolves() {
        let f = fixture();
        std::fs::write(f.grant.path().join("a.txt"), "hi").unwrap();
        let resolved = f.guard.resolve(&p(&f.grant, "a.txt")).unwrap();
        assert!(resolved.ends_with("a.txt"));
        assert_eq!(std::fs::read_to_string(resolved).unwrap(), "hi");
    }

    #[test]
    fn relative_and_tilde_paths_rejected() {
        let f = fixture();
        assert!(matches!(
            f.guard.resolve("relative/path.txt"),
            Err(SandboxError::NotAbsolute(_))
        ));
        assert!(matches!(
            f.guard.resolve("~/Documents/x.txt"),
            Err(SandboxError::NotAbsolute(_))
        ));
    }

    #[test]
    fn parent_traversal_rejected_even_if_it_would_land_inside() {
        let f = fixture();
        let sneaky = format!("{}/sub/../a.txt", f.grant.path().display());
        assert_eq!(f.guard.resolve(&sneaky), Err(SandboxError::ParentTraversal));
    }

    #[test]
    fn absolute_path_outside_grant_rejected() {
        let f = fixture();
        assert_eq!(
            f.guard.resolve(&p(&f.outside, "b.txt")),
            Err(SandboxError::OutsideGrants)
        );
    }

    #[test]
    fn nonexistent_path_inside_grant_allowed_for_creation() {
        let f = fixture();
        let resolved = f
            .guard
            .resolve(&p(&f.grant, "new-dir/deeper/new.txt"))
            .unwrap();
        assert!(resolved.starts_with(&f.guard.roots()[0]));
        assert!(resolved.ends_with("new-dir/deeper/new.txt"));
    }

    #[test]
    fn leaf_symlink_pointing_outside_rejected() {
        let f = fixture();
        std::fs::write(f.outside.path().join("secret.txt"), "s").unwrap();
        symlink(
            f.outside.path().join("secret.txt"),
            f.grant.path().join("link.txt"),
        )
        .unwrap();
        assert_eq!(
            f.guard.resolve(&p(&f.grant, "link.txt")),
            Err(SandboxError::OutsideGrants)
        );
    }

    #[test]
    fn intermediate_symlinked_dir_pointing_outside_rejected() {
        let f = fixture();
        symlink(f.outside.path(), f.grant.path().join("linkdir")).unwrap();
        // Existing target through the link:
        std::fs::write(f.outside.path().join("c.txt"), "c").unwrap();
        assert_eq!(
            f.guard.resolve(&p(&f.grant, "linkdir/c.txt")),
            Err(SandboxError::OutsideGrants)
        );
        // Non-existent target through the link (creation attempt):
        assert_eq!(
            f.guard.resolve(&p(&f.grant, "linkdir/new.txt")),
            Err(SandboxError::OutsideGrants)
        );
    }

    #[test]
    fn symlink_pointing_inside_grant_allowed_and_resolved() {
        let f = fixture();
        std::fs::write(f.grant.path().join("real.txt"), "r").unwrap();
        symlink(
            f.grant.path().join("real.txt"),
            f.grant.path().join("alias.txt"),
        )
        .unwrap();
        let resolved = f.guard.resolve(&p(&f.grant, "alias.txt")).unwrap();
        assert!(resolved.ends_with("real.txt"));
    }

    #[test]
    fn broken_symlink_rejected_for_content_access() {
        let f = fixture();
        symlink(
            f.outside.path().join("gone.txt"),
            f.grant.path().join("broken.txt"),
        )
        .unwrap();
        assert!(matches!(
            f.guard.resolve(&p(&f.grant, "broken.txt")),
            Err(SandboxError::Unresolvable(_))
        ));
    }

    #[test]
    fn resolve_entry_operates_on_the_link_itself() {
        let f = fixture();
        std::fs::write(f.outside.path().join("secret.txt"), "s").unwrap();
        symlink(
            f.outside.path().join("secret.txt"),
            f.grant.path().join("link.txt"),
        )
        .unwrap();
        // The entry (the symlink) is inside the grant → deletable as an entry.
        let resolved = f.guard.resolve_entry(&p(&f.grant, "link.txt")).unwrap();
        assert!(resolved.ends_with("link.txt"));
        assert!(resolved.starts_with(&f.guard.roots()[0]));
    }

    #[test]
    fn resolve_entry_outside_grant_rejected() {
        let f = fixture();
        std::fs::write(f.outside.path().join("d.txt"), "d").unwrap();
        assert_eq!(
            f.guard.resolve_entry(&p(&f.outside, "d.txt")),
            Err(SandboxError::OutsideGrants)
        );
    }

    #[test]
    fn resolve_entry_requires_existing_entry() {
        let f = fixture();
        assert!(matches!(
            f.guard.resolve_entry(&p(&f.grant, "nope.txt")),
            Err(SandboxError::Unresolvable(_))
        ));
    }

    #[test]
    fn multiple_grants_are_additive() {
        let g1 = TempDir::new().unwrap();
        let g2 = TempDir::new().unwrap();
        let guard = PathGuard::new([g1.path().to_path_buf(), g2.path().to_path_buf()]).unwrap();
        std::fs::write(g2.path().join("x.txt"), "x").unwrap();
        assert!(
            guard
                .resolve(&g2.path().join("x.txt").to_string_lossy())
                .is_ok()
        );
    }

    #[test]
    fn mock_trasher_moves_to_graveyard() {
        let f = fixture();
        let graveyard = TempDir::new().unwrap();
        let trasher = testutil::MockTrasher::new(graveyard.path().to_path_buf());
        let victim = f.grant.path().join("bye.txt");
        std::fs::write(&victim, "bye").unwrap();
        trasher.trash(&victim).unwrap();
        assert!(!victim.exists());
        assert!(graveyard.path().join("bye.txt").exists());
        assert_eq!(trasher.trashed.lock().unwrap().len(), 1);
    }
}
