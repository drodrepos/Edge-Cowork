//! PDF text through Apple's PDFKit: the shell's side of the engine's PDF
//! seam, kept with the other framework integrations. A document is
//! opened and read on whichever thread asks; PDFKit allows that for a
//! document nobody is displaying.

use std::path::Path;

use edge_core::office::pdf::{PdfDocument, PdfError, PdfReader};
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2_foundation::{NSString, NSURL};
use objc2_pdf_kit::PDFDocument;

pub struct PdfKit;

struct Opened(Retained<PDFDocument>);

impl PdfDocument for Opened {
    fn page_count(&self) -> usize {
        unsafe { self.0.pageCount() }
    }

    fn page_text(&self, index: usize) -> String {
        unsafe { self.0.pageAtIndex(index) }
            .and_then(|page| unsafe { page.string() })
            .map(|s| s.to_string())
            .unwrap_or_default()
    }
}

impl PdfReader for PdfKit {
    fn open(&self, path: &Path) -> Result<Box<dyn PdfDocument>, PdfError> {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        let doc = unsafe { PDFDocument::initWithURL(PDFDocument::alloc(), &url) }
            .ok_or_else(|| PdfError::Unreadable("PDFKit could not open it as a PDF".into()))?;
        // Encrypted with an empty password opens unlocked and reads fine;
        // only a document PDFKit could not unlock is refused.
        if unsafe { doc.isLocked() } {
            return Err(PdfError::Locked);
        }
        Ok(Box::new(Opened(doc)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-page PDF written by hand, with a real cross-reference table
    /// so PDFKit has nothing to repair.
    fn one_page_pdf(text: &str) -> Vec<u8> {
        let content = format!("BT /F1 24 Tf 20 60 Td ({text}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 144] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, obj) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.push_str(&format!("{} 0 obj\n{obj}\nendobj\n", i + 1));
        }
        let xref = out.len();
        out.push_str(&format!(
            "xref\n0 {}\n0000000000 65535 f \n",
            objects.len() + 1
        ));
        for o in offsets {
            out.push_str(&format!("{o:010} 00000 n \n"));
        }
        out.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        ));
        out.into_bytes()
    }

    #[test]
    fn pdfkit_reads_a_hand_written_page() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("hello.pdf");
        std::fs::write(&path, one_page_pdf("Hello PDF")).unwrap();
        let doc = PdfKit.open(&path).unwrap();
        assert_eq!(doc.page_count(), 1);
        assert_eq!(doc.page_text(0).trim(), "Hello PDF");
        assert_eq!(doc.page_text(5), "");
    }

    #[test]
    fn a_file_that_is_not_a_pdf_is_unreadable_not_a_crash() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("not.pdf");
        std::fs::write(&path, b"%PDF-1.4\ngarbage").unwrap();
        let err = PdfKit.open(&path).err();
        let missing = PdfKit.open(&dir.path().join("absent.pdf")).err();
        assert!(
            matches!(missing, Some(PdfError::Unreadable(_))),
            "{missing:?}"
        );
        // PDFKit may repair a damaged file into an empty document or
        // refuse it; both are an ordinary result, never a panic.
        if let Some(e) = err {
            assert!(matches!(e, PdfError::Unreadable(_)), "{e:?}");
        }
    }
}
