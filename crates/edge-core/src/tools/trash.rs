//! What a destructive approval card itemises.
//!
//! "Move 3 items to Trash" is a headline, not a decision's worth of
//! information. The card also names each entry, says whether it is a file
//! or a folder, and how big — the blast-radius signal — and carries the
//! model's one-line reason for asking. The plan's words: "file list +
//! sizes + Trash note", with `reason` shown.
//!
//! The runtime computes this ONCE, when the card is made, and persists it
//! on the approval entry. A card rebuilt after a restart then shows the
//! list the user first saw (the frontend rebuilds parked cards from the
//! log, not from a live event), and the log — the local evidence record —
//! holds what was proposed. Sizes are therefore "as of when the card was
//! made"; a folder that grew while the card sat parked is still the same
//! folder, and the Trash is recoverable either way.
//!
//! The card and the tool read ONE view of the batch — [`plan`] — so what
//! is listed is what moves. The first version let them disagree: the list
//! deduped on the raw string, the tool on the resolved path, and the title
//! on nothing, so one file could be "2 items" over a one-row list.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sandbox::{PathGuard, SandboxError};

/// Folder walks stop counting here. The card needs an order of magnitude
/// ("1,000+ items"), not an exact figure, and an unbounded walk of a huge
/// tree would hold the card for as long as the walk takes.
pub const TRASH_WALK_CAP: u64 = 1000;

/// A tool's answer to "what would this call send to the Trash?": the raw
/// paths as the model gave them, plus its stated reason. The runtime
/// resolves and stats them — see [`describe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashProposal {
    pub paths: Vec<String>,
    pub reason: Option<String>,
}

/// What kind of entry a path names, as the card says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum TrashItemKind {
    File,
    Folder,
    /// A symlink. The link itself goes to the Trash; its target stays.
    Link,
    /// Nothing there (the call will fail on it).
    Missing,
    /// The sandbox will not touch it (the call will fail on it).
    Outside,
    /// The same entry as one named earlier in the batch — also in another
    /// spelling or case. Nothing of its own moves.
    Repeat,
    /// Inside a folder named earlier in the batch: it moves with the
    /// folder. Nothing of its own to do.
    Nested,
}

/// One entry bound for the Trash, as it was when the card was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct TrashItem {
    /// The path as the model gave it.
    pub path: String,
    pub kind: TrashItemKind,
    /// A file's size; a folder's total file bytes (a lower bound when
    /// `capped`). Absent for links, missing and outside entries, and for a
    /// folder that could not be listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub bytes: Option<u64>,
    /// Folders only: entries inside, counted recursively — files, folders
    /// and links alike (a lower bound when `capped`). Absent on a folder
    /// that could not be listed: unknown is not zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub items: Option<u64>,
    /// The folder walk stopped at [`TRASH_WALK_CAP`]: `items` and `bytes`
    /// are floors, not totals.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub capped: bool,
}

/// The itemised half of a destructive card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct TrashDetail {
    /// The model's one line on why, verbatim. Absent when it gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reason: Option<String>,
    /// One row per path, in the order the model named them — including
    /// the ones that go with another ([`plan`]), labelled as such, so the
    /// rows and the title's count agree.
    pub items: Vec<TrashItem>,
}

/// Why a proposed path has nothing of its own to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    /// The same entry as one named earlier — verbatim, in another spelling
    /// (`/g/./a` for `/g/a`), or in another case on a case-insensitive
    /// volume.
    Repeat,
    /// Inside a folder named earlier: trashing the folder moves it, and
    /// trying it afterwards would fail on the vanished parent and turn a
    /// whole success into a half-done error.
    Nested,
}

/// One proposed path, as the batch will treat it. In the model's order,
/// one per path, so the card can show one row per path and the title's
/// count matches what is listed.
#[derive(Debug)]
pub enum Planned {
    /// An entry the batch sends to the Trash.
    Entry { raw: String, path: PathBuf },
    /// A path the sandbox could not resolve. The tool refuses the whole
    /// batch on it; the card names it ("not found", "outside the working
    /// folders") so the user can see why.
    Unresolved { raw: String, error: SandboxError },
    /// Goes with another entry of the batch; nothing of its own to do.
    Folded { raw: String, why: Fold },
}

impl Planned {
    pub fn raw(&self) -> &str {
        match self {
            Planned::Entry { raw, .. }
            | Planned::Unresolved { raw, .. }
            | Planned::Folded { raw, .. } => raw,
        }
    }
}

/// The one view of a batch that both the card and the tool read.
#[derive(Debug)]
pub struct Plan {
    pub planned: Vec<Planned>,
    /// The raw paths of every [`Planned::Folded`] entry, for the result.
    pub folded: Vec<String>,
}

/// What makes two resolved entries the same: the inode, when the entry
/// can be stat'd — so `/g/a`, `/g/./a` and, on a case-insensitive volume,
/// `/g/A` are one entry — else the resolved path.
#[derive(PartialEq, Eq)]
enum Identity {
    Inode(u64, u64),
    Path(PathBuf),
}

fn identity(path: &Path) -> Identity {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            use std::os::unix::fs::MetadataExt;
            Identity::Inode(meta.dev(), meta.ino())
        }
        Err(_) => Identity::Path(path.to_path_buf()),
    }
}

/// Resolve a proposed batch as entries (a link is the link, never its
/// target — `resolve_entry`), fold repeats and nested entries, keep the
/// order the model used. Stats only what folding needs.
///
/// Repeats are decided by entry identity, not by spelling: the sandbox
/// keeps the typed leaf name, so `drafts` and `Drafts` resolve to
/// different strings for one folder on the default (case-insensitive)
/// macOS volume, and the first version missed exactly that (review of
/// 2026-08-21). Nesting is decided against the folder's canonical path,
/// for real folders only — a link to a folder moves as a link and takes
/// nothing with it.
pub fn plan(guard: &PathGuard, raws: &[String]) -> Plan {
    let mut planned: Vec<Planned> = Vec::with_capacity(raws.len());
    let mut seen: Vec<Identity> = Vec::new();
    for raw in raws {
        if planned.iter().any(|p| p.raw() == raw) {
            planned.push(Planned::Folded {
                raw: raw.clone(),
                why: Fold::Repeat,
            });
            continue;
        }
        match guard.resolve_entry(raw) {
            Ok(path) => {
                let id = identity(&path);
                if seen.contains(&id) {
                    planned.push(Planned::Folded {
                        raw: raw.clone(),
                        why: Fold::Repeat,
                    });
                } else {
                    seen.push(id);
                    planned.push(Planned::Entry {
                        raw: raw.clone(),
                        path,
                    });
                }
            }
            Err(error) => planned.push(Planned::Unresolved {
                raw: raw.clone(),
                error,
            }),
        }
    }
    let folders: Vec<PathBuf> = planned
        .iter()
        .filter_map(|p| match p {
            Planned::Entry { path, .. } => {
                let meta = std::fs::symlink_metadata(path).ok()?;
                // symlink_metadata: a link to a folder is not a folder here.
                if meta.is_dir() {
                    std::fs::canonicalize(path).ok()
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect();
    let planned: Vec<Planned> = planned
        .into_iter()
        .map(|p| match p {
            // The entry's parent is already canonical (resolve_entry), so a
            // component-wise prefix test against the canonical folder is
            // exact whatever case the model typed.
            Planned::Entry { raw, path }
                if folders.iter().any(|f| path != *f && path.starts_with(f)) =>
            {
                Planned::Folded {
                    raw,
                    why: Fold::Nested,
                }
            }
            other => other,
        })
        .collect();
    let folded = planned
        .iter()
        .filter_map(|p| match p {
            Planned::Folded { raw, .. } => Some(raw.clone()),
            _ => None,
        })
        .collect();
    Plan { planned, folded }
}

/// Resolve and stat every proposed path. Does real filesystem work —
/// callers run it off the async worker.
pub fn describe(guard: &PathGuard, proposal: TrashProposal) -> TrashDetail {
    describe_with_cap(guard, proposal, TRASH_WALK_CAP)
}

/// [`describe`] with the folder-walk cap as a parameter, so a test can hit
/// the cap without creating a thousand files.
fn describe_with_cap(guard: &PathGuard, proposal: TrashProposal, cap: u64) -> TrashDetail {
    let plan = plan(guard, &proposal.paths);
    let items = plan
        .planned
        .into_iter()
        .map(|p| match p {
            Planned::Entry { raw, path } => describe_entry(raw, &path, cap),
            Planned::Unresolved { raw, error } => bare(
                raw,
                match error {
                    SandboxError::Unresolvable(_) => TrashItemKind::Missing,
                    _ => TrashItemKind::Outside,
                },
            ),
            Planned::Folded { raw, why } => bare(
                raw,
                match why {
                    Fold::Repeat => TrashItemKind::Repeat,
                    Fold::Nested => TrashItemKind::Nested,
                },
            ),
        })
        .collect();
    TrashDetail {
        reason: proposal.reason,
        items,
    }
}

fn bare(raw: String, kind: TrashItemKind) -> TrashItem {
    TrashItem {
        path: raw,
        kind,
        bytes: None,
        items: None,
        capped: false,
    }
}

fn describe_entry(raw: String, path: &Path, cap: u64) -> TrashItem {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        // It was there when the plan resolved it and is gone now.
        return bare(raw, TrashItemKind::Missing);
    };
    if meta.file_type().is_symlink() {
        return bare(raw, TrashItemKind::Link);
    }
    if meta.is_dir() {
        return match walk(path, cap) {
            Some(walk) => TrashItem {
                path: raw,
                kind: TrashItemKind::Folder,
                bytes: Some(walk.bytes),
                items: Some(walk.items),
                capped: walk.capped,
            },
            // Unlistable: the card must not call it empty.
            None => bare(raw, TrashItemKind::Folder),
        };
    }
    TrashItem {
        path: raw,
        kind: TrashItemKind::File,
        bytes: Some(meta.len()),
        items: None,
        capped: false,
    }
}

struct Walk {
    items: u64,
    bytes: u64,
    capped: bool,
}

/// Count a folder's entries and sum its file bytes without following
/// links and without descending into a linked folder — the Trash move
/// takes the link, not what it points at — stopping at `cap` entries.
/// `None` when the folder itself cannot be listed: its contents are
/// unknown, which is not the same as empty. A subfolder that cannot be
/// listed still counts as one entry (its parent listed it); what it holds
/// stays uncounted.
fn walk(dir: &Path, cap: u64) -> Option<Walk> {
    std::fs::read_dir(dir).ok()?;
    let mut out = Walk {
        items: 0,
        bytes: 0,
        capped: false,
    };
    for entry in walkdir::WalkDir::new(dir)
        .follow_links(false)
        .min_depth(1)
        .into_iter()
        .flatten()
    {
        if out.items >= cap {
            out.capped = true;
            return Some(out);
        }
        out.items += 1;
        if entry.file_type().is_file()
            && let Ok(meta) = entry.metadata()
        {
            out.bytes += meta.len();
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    struct Fx {
        grant: TempDir,
        outside: TempDir,
        guard: PathGuard,
    }

    fn fx() -> Fx {
        let grant = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let guard = PathGuard::new([grant.path().to_path_buf()]).unwrap();
        Fx {
            grant,
            outside,
            guard,
        }
    }

    fn raw(dir: &TempDir, name: &str) -> String {
        dir.path().join(name).to_string_lossy().into_owned()
    }

    fn proposal(paths: Vec<String>, reason: Option<&str>) -> TrashProposal {
        TrashProposal {
            paths,
            reason: reason.map(String::from),
        }
    }

    fn names(d: &TrashDetail) -> Vec<&str> {
        d.items
            .iter()
            .map(|i| i.path.rsplit('/').next().unwrap())
            .collect()
    }

    #[test]
    fn a_file_reports_its_size_and_the_reason_rides_along() {
        let f = fx();
        std::fs::write(f.grant.path().join("a.txt"), "hello").unwrap();
        let d = describe(
            &f.guard,
            proposal(vec![raw(&f.grant, "a.txt")], Some("superseded")),
        );
        assert_eq!(d.reason.as_deref(), Some("superseded"));
        assert_eq!(d.items.len(), 1);
        let item = &d.items[0];
        assert_eq!(item.kind, TrashItemKind::File);
        assert_eq!(item.bytes, Some(5));
        assert_eq!(item.items, None);
        assert!(!item.capped);
        assert_eq!(item.path, raw(&f.grant, "a.txt"));
    }

    #[test]
    fn a_folder_counts_entries_recursively_and_sums_file_bytes() {
        let f = fx();
        let dir = f.grant.path().join("docs");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("one.md"), "12345").unwrap(); // 5
        std::fs::write(dir.join("sub").join("two.md"), "1234567").unwrap(); // 7
        let d = describe(&f.guard, proposal(vec![raw(&f.grant, "docs")], None));
        let item = &d.items[0];
        assert_eq!(item.kind, TrashItemKind::Folder);
        // one.md, sub, sub/two.md
        assert_eq!(item.items, Some(3));
        assert_eq!(item.bytes, Some(12));
        assert!(!item.capped);
        assert_eq!(d.reason, None);
    }

    #[test]
    fn an_empty_folder_is_a_folder_with_zero_items() {
        let f = fx();
        std::fs::create_dir(f.grant.path().join("empty")).unwrap();
        let d = describe(&f.guard, proposal(vec![raw(&f.grant, "empty")], None));
        assert_eq!(d.items[0].kind, TrashItemKind::Folder);
        assert_eq!(d.items[0].items, Some(0));
        assert_eq!(d.items[0].bytes, Some(0));
    }

    /// Reviewer reproduction (2026-08-21): a folder the app cannot list
    /// read as "folder · empty" — the inverse of the truth. Unknown is
    /// reported as unknown.
    #[test]
    fn an_unlistable_folder_reports_unknown_contents_not_empty() {
        use std::os::unix::fs::PermissionsExt;
        let f = fx();
        let dir = f.grant.path().join("locked");
        std::fs::create_dir(&dir).unwrap();
        for n in ["a", "b", "c"] {
            std::fs::write(dir.join(n), "0123456789").unwrap();
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let d = describe(&f.guard, proposal(vec![raw(&f.grant, "locked")], None));
        // Restore before asserting so a failure still cleans up.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(d.items[0].kind, TrashItemKind::Folder);
        assert_eq!(d.items[0].items, None, "unknown, not zero");
        assert_eq!(d.items[0].bytes, None);
        assert!(!d.items[0].capped);
    }

    #[test]
    fn the_walk_stops_at_the_cap_and_says_so() {
        let f = fx();
        let dir = f.grant.path().join("many");
        std::fs::create_dir(&dir).unwrap();
        for i in 0..10 {
            std::fs::write(dir.join(format!("{i}.txt")), "x").unwrap();
        }
        let d = describe_with_cap(&f.guard, proposal(vec![raw(&f.grant, "many")], None), 4);
        let item = &d.items[0];
        assert!(item.capped, "the cap was hit");
        assert_eq!(item.items, Some(4), "counting stopped at the cap");
        assert!(
            item.bytes.unwrap() <= 4,
            "bytes are a floor, never beyond the cap"
        );

        // Exactly at the cap is not capped: every entry was seen.
        let d = describe_with_cap(&f.guard, proposal(vec![raw(&f.grant, "many")], None), 10);
        assert!(!d.items[0].capped);
        assert_eq!(d.items[0].items, Some(10));
    }

    #[test]
    fn a_link_is_a_link_and_a_linked_folder_is_not_walked() {
        let f = fx();
        // A link inside the grant pointing outside: delete_path would
        // trash the link itself, so the card must not describe (or size)
        // the target.
        std::fs::write(f.outside.path().join("secret.txt"), "0123456789").unwrap();
        symlink(
            f.outside.path().join("secret.txt"),
            f.grant.path().join("link.txt"),
        )
        .unwrap();
        let d = describe(&f.guard, proposal(vec![raw(&f.grant, "link.txt")], None));
        assert_eq!(d.items[0].kind, TrashItemKind::Link);
        assert_eq!(d.items[0].bytes, None);

        // A folder holding a link to an outside folder full of files: the
        // link counts as one entry, nothing behind it is counted.
        let big = f.outside.path().join("big");
        std::fs::create_dir(&big).unwrap();
        for i in 0..5 {
            std::fs::write(big.join(format!("{i}.txt")), "xxxx").unwrap();
        }
        let dir = f.grant.path().join("holder");
        std::fs::create_dir(&dir).unwrap();
        symlink(&big, dir.join("big-link")).unwrap();
        let d = describe(&f.guard, proposal(vec![raw(&f.grant, "holder")], None));
        assert_eq!(d.items[0].kind, TrashItemKind::Folder);
        assert_eq!(d.items[0].items, Some(1));
        assert_eq!(d.items[0].bytes, Some(0));
    }

    #[test]
    fn missing_and_outside_entries_are_named_as_such() {
        let f = fx();
        std::fs::write(f.outside.path().join("o.txt"), "o").unwrap();
        let d = describe(
            &f.guard,
            proposal(
                vec![
                    raw(&f.grant, "nope.txt"),
                    raw(&f.outside, "o.txt"),
                    "relative/path.txt".into(),
                ],
                None,
            ),
        );
        assert_eq!(d.items[0].kind, TrashItemKind::Missing);
        assert_eq!(d.items[1].kind, TrashItemKind::Outside);
        assert_eq!(d.items[2].kind, TrashItemKind::Outside);
        assert!(
            d.items
                .iter()
                .all(|i| i.bytes.is_none() && i.items.is_none())
        );
    }

    /// Reviewer reproduction (2026-08-21): the list, the title and the
    /// tool each deduped on a different key. Now there is one plan: a
    /// repeat — verbatim or as a textual variant — is one row, and an
    /// entry inside a proposed folder is folded into the folder.
    #[test]
    fn repeats_variants_and_nested_entries_fold_into_one_plan() {
        let f = fx();
        std::fs::write(f.grant.path().join("a.txt"), "a").unwrap();
        std::fs::write(f.grant.path().join("b.txt"), "bb").unwrap();
        let drafts = f.grant.path().join("drafts");
        std::fs::create_dir(&drafts).unwrap();
        std::fs::write(drafts.join("old.md"), "old").unwrap();
        let variant = f
            .grant
            .path()
            .join(".")
            .join("a.txt")
            .to_string_lossy()
            .into_owned();
        let raws = vec![
            raw(&f.grant, "b.txt"),
            raw(&f.grant, "a.txt"),
            raw(&f.grant, "b.txt"),
            variant.clone(),
            raw(&f.grant, "drafts"),
            raw(&f.grant, "drafts/old.md"),
        ];

        let p = plan(&f.guard, &raws);
        // One planned entry per path, in order; the folded ones say why.
        let shape: Vec<String> = p
            .planned
            .iter()
            .map(|x| match x {
                Planned::Entry { .. } => format!("entry {}", x.raw().rsplit('/').next().unwrap()),
                Planned::Folded { why, .. } => {
                    format!("{why:?} {}", x.raw().rsplit('/').next().unwrap())
                }
                Planned::Unresolved { .. } => "unresolved".into(),
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                "entry b.txt",
                "entry a.txt",
                "Repeat b.txt",
                "Repeat a.txt",
                "entry drafts",
                "Nested old.md"
            ]
        );
        assert_eq!(
            p.folded,
            vec![
                raw(&f.grant, "b.txt"),
                variant,
                raw(&f.grant, "drafts/old.md")
            ]
        );

        // The card reads the same plan: one row per path, folded ones
        // labelled, so the rows match the title's count.
        let d = describe(&f.guard, proposal(raws, None));
        assert_eq!(
            names(&d),
            vec!["b.txt", "a.txt", "b.txt", "a.txt", "drafts", "old.md"]
        );
        let kinds: Vec<TrashItemKind> = d.items.iter().map(|i| i.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TrashItemKind::File,
                TrashItemKind::File,
                TrashItemKind::Repeat,
                TrashItemKind::Repeat,
                TrashItemKind::Folder,
                TrashItemKind::Nested
            ]
        );
        assert_eq!(d.items[4].items, Some(1));
        assert!(d.items[5].bytes.is_none() && d.items[5].items.is_none());
    }

    /// Reviewer reproduction (2026-08-21): on the default macOS volume
    /// names compare case-insensitively, and the sandbox keeps the leaf
    /// name as typed — so `drafts` typed for an on-disk `Drafts` neither
    /// repeat- nor nested-folded by string comparison. Identity and the
    /// canonical folder path fold them. Skipped on a case-sensitive volume,
    /// where the spelling really names something else.
    #[test]
    fn folding_sees_through_case_on_a_case_insensitive_volume() {
        let f = fx();
        let on_disk = f.grant.path().join("Drafts");
        std::fs::create_dir(&on_disk).unwrap();
        std::fs::write(on_disk.join("old.md"), "old").unwrap();
        if std::fs::metadata(f.grant.path().join("DRAFTS")).is_err() {
            eprintln!("case-sensitive volume: nothing to fold by case here");
            return;
        }
        let raws = vec![
            raw(&f.grant, "drafts"),
            raw(&f.grant, "drafts/old.md"),
            raw(&f.grant, "DRAFTS"),
        ];
        let p = plan(&f.guard, &raws);
        assert!(
            matches!(&p.planned[0], Planned::Entry { .. }),
            "{:?}",
            p.planned
        );
        assert!(
            matches!(
                &p.planned[1],
                Planned::Folded {
                    why: Fold::Nested,
                    ..
                }
            ),
            "{:?}",
            p.planned
        );
        assert!(
            matches!(
                &p.planned[2],
                Planned::Folded {
                    why: Fold::Repeat,
                    ..
                }
            ),
            "{:?}",
            p.planned
        );

        // A link to a folder is not a folder: nothing inside it folds.
        symlink(&on_disk, f.grant.path().join("drafts-link")).unwrap();
        let p = plan(
            &f.guard,
            &[
                raw(&f.grant, "drafts-link"),
                raw(&f.grant, "drafts-link/old.md"),
            ],
        );
        assert!(matches!(&p.planned[0], Planned::Entry { .. }));
        assert!(
            matches!(&p.planned[1], Planned::Entry { .. }),
            "through a link the child stays its own entry: {:?}",
            p.planned
        );
    }

    #[test]
    fn serde_shape_omits_what_is_absent_and_reads_it_back() {
        let d = TrashDetail {
            reason: None,
            items: vec![TrashItem {
                path: "/g/x".into(),
                kind: TrashItemKind::Missing,
                bytes: None,
                items: None,
                capped: false,
            }],
        };
        let json = serde_json::to_string(&d).unwrap();
        assert_eq!(json, r#"{"items":[{"path":"/g/x","kind":"missing"}]}"#);
        let back: TrashDetail = serde_json::from_str(&json).unwrap();
        assert_eq!(back, d);

        let full = TrashDetail {
            reason: Some("why".into()),
            items: vec![TrashItem {
                path: "/g/d".into(),
                kind: TrashItemKind::Folder,
                bytes: Some(10),
                items: Some(1000),
                capped: true,
            }],
        };
        let json = serde_json::to_string(&full).unwrap();
        assert_eq!(
            json,
            r#"{"reason":"why","items":[{"path":"/g/d","kind":"folder","bytes":10,"items":1000,"capped":true}]}"#
        );
        assert_eq!(serde_json::from_str::<TrashDetail>(&json).unwrap(), full);
    }
}
