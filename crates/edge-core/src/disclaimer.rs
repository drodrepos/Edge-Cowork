//! The first-run disclaimer: its text, built into the app from
//! `DISCLAIMER.md`, and its version, a digest of that exact text.

use std::sync::LazyLock;

pub const TEXT: &str = include_str!("../../../DISCLAIMER.md");

static VERSION: LazyLock<String> = LazyLock::new(|| crate::digest::of_bytes(TEXT.as_bytes()));

pub fn version() -> &'static str {
    &VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_the_digest_of_the_text() {
        assert_eq!(version(), crate::digest::of_bytes(TEXT.as_bytes()));
        assert_eq!(version().len(), 64);
    }

    #[test]
    fn text_opens_with_its_title() {
        assert!(TEXT.starts_with("# Before you start\n"));
    }
}
