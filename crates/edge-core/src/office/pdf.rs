//! The PDF seam. The engine has no PDF parser of its own: the desktop
//! shell supplies one built on the platform's framework, and tests supply
//! a fake. Everything the reader needs from a PDF is the page count and
//! each page's text.

use std::path::Path;

use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PdfError {
    #[error("is password-protected; remove the password and try again")]
    Locked,
    #[error("could not be read: {0}")]
    Unreadable(String),
    #[error("cannot be read in this build of the app")]
    Unavailable,
}

/// An opened PDF. Lives on the thread that opened it; the tool never
/// moves one across threads.
pub trait PdfDocument {
    fn page_count(&self) -> usize;
    /// The text of one page, 0-based; empty for a page with no text
    /// layer (a scan) or an index past the end.
    fn page_text(&self, index: usize) -> String;
}

pub trait PdfReader: Send + Sync {
    fn open(&self, path: &Path) -> Result<Box<dyn PdfDocument>, PdfError>;
}

/// The reader for builds without a platform PDF framework.
pub struct NoPdf;

impl PdfReader for NoPdf {
    fn open(&self, _path: &Path) -> Result<Box<dyn PdfDocument>, PdfError> {
        Err(PdfError::Unavailable)
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::time::Duration;

    /// A PDF reader that answers from memory: pages of text, a locked
    /// file, or a slow open for the timeout.
    pub struct FakePdf {
        pub pages: Vec<String>,
        pub locked: bool,
        /// How long `open` takes: PDFKit's open cannot be interrupted.
        pub delay: Duration,
        /// How long each page's text takes, for the deadline between pages.
        pub page_delay: Duration,
    }

    impl FakePdf {
        pub fn pages(pages: &[&str]) -> Self {
            Self {
                pages: pages.iter().map(|p| p.to_string()).collect(),
                locked: false,
                delay: Duration::ZERO,
                page_delay: Duration::ZERO,
            }
        }
    }

    struct Pages(Vec<String>, Duration);

    impl PdfDocument for Pages {
        fn page_count(&self) -> usize {
            self.0.len()
        }
        fn page_text(&self, index: usize) -> String {
            std::thread::sleep(self.1);
            self.0.get(index).cloned().unwrap_or_default()
        }
    }

    impl PdfReader for FakePdf {
        fn open(&self, _path: &Path) -> Result<Box<dyn PdfDocument>, PdfError> {
            std::thread::sleep(self.delay);
            if self.locked {
                return Err(PdfError::Locked);
            }
            Ok(Box::new(Pages(self.pages.clone(), self.page_delay)))
        }
    }
}
