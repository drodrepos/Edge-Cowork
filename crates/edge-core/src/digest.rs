//! Content digests: the one fact the read-before-overwrite rule rests on.
//!
//! A whole-file write replaces the file with content the model composed
//! against whatever it last saw. The question that decides whether that is
//! safe is not "when did it look" or "who changed the file" — it is
//! whether the file is still the one it looked at. A digest answers that
//! directly, so the rule needs no freshness window, no list of things that
//! reset one, and no record of who wrote which bytes.
//!
//! Digests are recorded by the tools that see a whole file, in their own
//! result, and read back off the log. Nothing is tracked: the log already
//! says what the assistant has seen, and a log entry cannot drift from
//! itself.
//!
//! SHA-256 rather than a fast non-cryptographic hash. This is a boundary
//! between the model's content and the user's files, so a digest an
//! adversary could collide with is not one worth checking.

use std::path::Path;

use sha2::{Digest, Sha256};

/// Recorded in place of a digest for a path that holds NO file, so a card
/// can say "there was nothing here" as distinct from "nothing was
/// checked". Not a possible digest value: every real one is 64 hex
/// characters.
pub const ABSENT: &str = "absent";

/// The digest of bytes already in memory.
pub fn of_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(&hasher.finalize())
}

/// The digest of a file on disk, streamed so a 500 MB file costs a fixed
/// buffer rather than 500 MB.
///
/// `io::copy` rather than a hand-rolled read loop: it retries
/// `ErrorKind::Interrupted`, which a hand-rolled loop reported as a plain
/// failure. An error here means the caller cannot check the file, and the
/// callers treat "cannot check" as "let the write through" — so a signal
/// arriving mid-read silently disabled the guard for that write
/// (twentieth round).
///
/// This blocks the calling thread for as long as the read takes. Callers
/// on the async executor must run it through `spawn_blocking`; blocking
/// the executor would freeze every session, not just the one waiting.
pub fn of_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_file_and_its_bytes_agree() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f.txt");
        // Larger than one chunk, so the streaming loop is what is tested
        // rather than a single-read special case.
        let body = "the user's careful work\n".repeat(10_000);
        std::fs::write(&path, &body).unwrap();
        assert_eq!(of_file(&path).unwrap(), of_bytes(body.as_bytes()));
    }

    #[test]
    fn one_changed_byte_changes_the_digest() {
        assert_ne!(of_bytes(b"the original"), of_bytes(b"the originaL"));
    }

    #[test]
    fn an_empty_file_has_a_digest_like_any_other() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("empty.txt");
        std::fs::write(&path, "").unwrap();
        // Not None, not "": an empty file is a state the assistant can
        // have seen, and it must be distinguishable from never having
        // looked.
        assert_eq!(of_file(&path).unwrap(), of_bytes(b""));
    }
}
