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
}

/// One entry bound for the Trash, as it was when the card was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct TrashItem {
    /// The path as the model gave it.
    pub path: String,
    pub kind: TrashItemKind,
    /// A file's size; a folder's total file bytes (a lower bound when
    /// `capped`). Absent for links, missing and outside entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub bytes: Option<u64>,
    /// Folders only: entries inside, counted recursively — files, folders
    /// and links alike (a lower bound when `capped`).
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
    /// In the order the model named them; a path named twice appears once.
    pub items: Vec<TrashItem>,
}

/// Resolve and stat every proposed path. Does real filesystem work —
/// callers run it off the async worker.
pub fn describe(guard: &PathGuard, proposal: TrashProposal) -> TrashDetail {
    describe_with_cap(guard, proposal, TRASH_WALK_CAP)
}

/// [`describe`] with the folder-walk cap as a parameter, so a test can hit
/// the cap without creating a thousand files.
pub fn describe_with_cap(guard: &PathGuard, proposal: TrashProposal, cap: u64) -> TrashDetail {
    let mut items: Vec<TrashItem> = Vec::with_capacity(proposal.paths.len());
    for raw in proposal.paths {
        if items.iter().any(|i| i.path == raw) {
            continue;
        }
        items.push(describe_one(guard, raw, cap));
    }
    TrashDetail {
        reason: proposal.reason,
        items,
    }
}

fn describe_one(guard: &PathGuard, raw: String, cap: u64) -> TrashItem {
    let bare = |kind| TrashItem {
        path: raw.clone(),
        kind,
        bytes: None,
        items: None,
        capped: false,
    };
    // resolve_entry, not resolve: delete_path trashes the ENTRY (a link is
    // moved, never its target), so the card describes the same thing.
    let resolved = match guard.resolve_entry(&raw) {
        Ok(p) => p,
        Err(SandboxError::Unresolvable(_)) => return bare(TrashItemKind::Missing),
        Err(_) => return bare(TrashItemKind::Outside),
    };
    let Ok(meta) = std::fs::symlink_metadata(&resolved) else {
        // It was there when resolve_entry looked and is gone now.
        return bare(TrashItemKind::Missing);
    };
    if meta.file_type().is_symlink() {
        return bare(TrashItemKind::Link);
    }
    if meta.is_dir() {
        let walk = walk(&resolved, cap);
        return TrashItem {
            path: raw,
            kind: TrashItemKind::Folder,
            bytes: Some(walk.bytes),
            items: Some(walk.items),
            capped: walk.capped,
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
fn walk(dir: &Path, cap: u64) -> Walk {
    let mut out = Walk {
        items: 0,
        bytes: 0,
        capped: false,
    };
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        // A folder that cannot be listed still counts as itself (it was
        // counted when its parent listed it); its contents stay unknown.
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.items >= cap {
                out.capped = true;
                return out;
            }
            out.items += 1;
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            // DirEntry::metadata does not follow symlinks, so a linked
            // folder reads as a symlink here and is not descended into.
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                out.bytes += meta.len();
            }
        }
    }
    out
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

    #[test]
    fn order_is_kept_and_a_repeated_path_appears_once() {
        let f = fx();
        std::fs::write(f.grant.path().join("a.txt"), "a").unwrap();
        std::fs::write(f.grant.path().join("b.txt"), "bb").unwrap();
        let d = describe(
            &f.guard,
            proposal(
                vec![
                    raw(&f.grant, "b.txt"),
                    raw(&f.grant, "a.txt"),
                    raw(&f.grant, "b.txt"),
                ],
                None,
            ),
        );
        let names: Vec<&str> = d
            .items
            .iter()
            .map(|i| i.path.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(names, vec!["b.txt", "a.txt"]);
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
