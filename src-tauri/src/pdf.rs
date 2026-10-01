//! PDFs through Apple's PDFKit: the shell's side of the engine's PDF
//! seam, kept with the other framework integrations. A document is
//! opened, read, changed, and saved on whichever thread asks; PDFKit
//! allows that for a document nobody is displaying. New pages are drawn
//! by WebKit's printing (`pdf_print`).

use std::ffi::CStr;
use std::path::Path;
use std::ptr::NonNull;

use async_trait::async_trait;
use edge_core::office::Link;
use edge_core::office::pdf::{
    Build, Facts, Field, FieldKind, FillValue, Mark, Paper, Pdf, PdfDocument, PdfError,
};
use objc2::rc::Retained;
use objc2::{AllocAnyThread, msg_send};
use objc2_app_kit::NSColor;
use objc2_core_graphics::{
    CGPDFArray, CGPDFArrayRef, CGPDFDictionary, CGPDFDictionaryRef, CGPDFDocument, CGPDFInteger,
    CGPDFObject, CGPDFObjectRef, CGPDFObjectType, CGPDFPage, CGPDFStream, CGPDFStreamRef,
    CGPDFString, CGPDFStringRef,
};
use objc2_foundation::{
    NSArray, NSPoint, NSRect, NSSize, NSString, NSStringCompareOptions, NSURL, NSValue,
};
use objc2_pdf_kit::{
    PDFAnnotation, PDFAnnotationSubtypeHighlight, PDFAnnotationSubtypeLink,
    PDFAnnotationSubtypePopup, PDFAnnotationSubtypeText, PDFAnnotationSubtypeWidget,
    PDFAnnotationWidgetSubtypeButton, PDFAnnotationWidgetSubtypeChoice,
    PDFAnnotationWidgetSubtypeSignature, PDFAnnotationWidgetSubtypeText, PDFDisplayBox,
    PDFDocument, PDFPage, PDFTextAnnotationIconType, PDFWidgetCellState, PDFWidgetControlType,
};
use tauri::AppHandle;

pub struct PdfKit {
    app: AppHandle,
}

impl PdfKit {
    pub fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

struct Opened(Retained<PDFDocument>);

fn open_document(path: &Path) -> Result<Retained<PDFDocument>, PdfError> {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    let doc = unsafe { PDFDocument::initWithURL(PDFDocument::alloc(), &url) }
        .ok_or_else(|| PdfError::Unreadable("PDFKit could not open it as a PDF".into()))?;
    // Encrypted with an empty password opens unlocked and reads fine;
    // only a document PDFKit could not unlock is refused.
    if unsafe { doc.isLocked() } {
        return Err(PdfError::Locked);
    }
    Ok(doc)
}

fn text(s: Option<Retained<NSString>>) -> String {
    s.map(|s| s.to_string()).unwrap_or_default()
}

/// Whether two PDF names are the same. PDFKit gives an annotation's type
/// without the slash its own names for the types carry.
fn is(kind: &NSString, of: &NSString) -> bool {
    kind.to_string().trim_start_matches('/') == of.to_string().trim_start_matches('/')
}

fn pages(doc: &PDFDocument) -> Vec<Retained<PDFPage>> {
    (0..unsafe { doc.pageCount() })
        .filter_map(|i| unsafe { doc.pageAtIndex(i) })
        .collect()
}

fn annotation_type(a: &PDFAnnotation) -> Retained<NSString> {
    unsafe { a.r#type() }.unwrap_or_else(|| NSString::from_str(""))
}

/// The page's marks, in the order `marks()` and a removal count them:
/// every annotation but form widgets, links, and pop-ups.
fn marks_on(page: &PDFPage) -> Vec<Retained<PDFAnnotation>> {
    unsafe { page.annotations() }
        .iter()
        .filter(|a| {
            let kind = annotation_type(a);
            !is(&kind, unsafe { PDFAnnotationSubtypeWidget })
                && !is(&kind, unsafe { PDFAnnotationSubtypeLink })
                && !is(&kind, unsafe { PDFAnnotationSubtypePopup })
        })
        .collect()
}

/// A mark's kind in plain words.
fn mark_kind(pdf_name: &str) -> String {
    match pdf_name {
        "Text" => "note".into(),
        "Highlight" => "highlight".into(),
        "Underline" => "underline".into(),
        "StrikeOut" => "strikeout".into(),
        "FreeText" => "text box".into(),
        "Ink" => "drawing".into(),
        "Square" | "Circle" | "Line" | "Polygon" | "PolyLine" => "shape".into(),
        "Stamp" => "stamp".into(),
        "FileAttachment" => "attached file".into(),
        other => other.to_ascii_lowercase(),
    }
}

fn widgets(doc: &PDFDocument) -> Vec<(usize, Retained<PDFAnnotation>)> {
    pages(doc)
        .iter()
        .enumerate()
        .flat_map(|(i, page)| {
            unsafe { page.annotations() }
                .iter()
                .filter(|a| is(&annotation_type(a), unsafe { PDFAnnotationSubtypeWidget }))
                .map(|a| (i, a))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn widget_kind(a: &PDFAnnotation) -> FieldKind {
    let kind = unsafe { a.widgetFieldType() };
    if is(&kind, unsafe { PDFAnnotationWidgetSubtypeText }) {
        FieldKind::Text
    } else if is(&kind, unsafe { PDFAnnotationWidgetSubtypeChoice }) {
        FieldKind::Choice
    } else if is(&kind, unsafe { PDFAnnotationWidgetSubtypeSignature }) {
        FieldKind::Signature
    } else if is(&kind, unsafe { PDFAnnotationWidgetSubtypeButton }) {
        match unsafe { a.widgetControlType() } {
            PDFWidgetControlType::CheckBoxControl => FieldKind::Checkbox,
            PDFWidgetControlType::RadioButtonControl => FieldKind::Radio,
            _ => FieldKind::Button,
        }
    } else {
        FieldKind::Button
    }
}

fn is_on(a: &PDFAnnotation) -> bool {
    (unsafe { a.buttonWidgetState() }) == PDFWidgetCellState::OnState
}

fn key(name: &CStr) -> NonNull<std::ffi::c_char> {
    NonNull::new(name.as_ptr().cast_mut()).expect("a key is never null")
}

fn cg_dictionary(dict: CGPDFDictionaryRef, name: &CStr) -> Option<CGPDFDictionaryRef> {
    let mut out: CGPDFDictionaryRef = std::ptr::null_mut();
    (!dict.is_null() && unsafe { CGPDFDictionary::dictionary(dict, key(name), &mut out) })
        .then_some(out)
}

fn cg_has(dict: CGPDFDictionaryRef, name: &CStr) -> bool {
    let mut out: CGPDFObjectRef = std::ptr::null_mut();
    !dict.is_null() && unsafe { CGPDFDictionary::object(dict, key(name), &mut out) }
}

fn cg_integer(dict: CGPDFDictionaryRef, name: &CStr) -> Option<CGPDFInteger> {
    let mut out: CGPDFInteger = 0;
    (!dict.is_null() && unsafe { CGPDFDictionary::integer(dict, key(name), &mut out) })
        .then_some(out)
}

fn cg_name(dict: CGPDFDictionaryRef, name: &CStr) -> Option<String> {
    let mut out: *const std::ffi::c_char = std::ptr::null();
    if dict.is_null()
        || !unsafe { CGPDFDictionary::name(dict, key(name), &mut out) }
        || out.is_null()
    {
        return None;
    }
    Some(
        unsafe { CStr::from_ptr(out) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// Pictures counted in a resources dictionary's drawn objects: each image,
/// and the images inside the drawn groups it holds, a group counted once.
struct Pictures {
    count: usize,
    seen: std::collections::HashSet<usize>,
    depth: usize,
}

const GROUP_DEPTH: usize = 4;

fn count_pictures(resources: CGPDFDictionaryRef, tally: &mut Pictures) {
    let Some(objects) = cg_dictionary(resources, c"XObject") else {
        return;
    };
    if !tally.seen.insert(objects as usize) {
        return;
    }
    unsafe extern "C-unwind" fn each(
        _key: NonNull<std::ffi::c_char>,
        object: CGPDFObjectRef,
        info: *mut std::ffi::c_void,
    ) {
        let tally = unsafe { &mut *(info as *mut Pictures) };
        let mut stream: CGPDFStreamRef = std::ptr::null_mut();
        let is_stream = unsafe {
            CGPDFObject::value(
                object,
                CGPDFObjectType::Stream,
                (&mut stream as *mut CGPDFStreamRef).cast(),
            )
        };
        if !is_stream || stream.is_null() {
            return;
        }
        let dict = unsafe { CGPDFStream::dictionary(stream) };
        match cg_name(dict, c"Subtype").as_deref() {
            Some("Image") => tally.count += 1,
            Some("Form") if tally.depth < GROUP_DEPTH => {
                if let Some(inner) = cg_dictionary(dict, c"Resources") {
                    tally.depth += 1;
                    count_pictures(inner, tally);
                    tally.depth -= 1;
                }
            }
            _ => {}
        }
    }
    unsafe {
        CGPDFDictionary::apply_function(objects, Some(each), (tally as *mut Pictures).cast());
    }
}

fn cg_array(dict: CGPDFDictionaryRef, name: &CStr) -> Option<CGPDFArrayRef> {
    let mut out: CGPDFArrayRef = std::ptr::null_mut();
    (!dict.is_null() && unsafe { CGPDFDictionary::array(dict, key(name), &mut out) }).then_some(out)
}

/// How deep a form's field tree is followed.
const FIELD_DEPTH: usize = 16;

/// Whether any field in `fields`, or below it, is a signature field that
/// holds a signature. A field's kind may be given by a parent; each field
/// is looked at at most twice, so a tree that loops back on itself ends.
fn holds_signature(
    fields: CGPDFArrayRef,
    parent_is_sig: bool,
    depth: usize,
    seen: &mut std::collections::HashSet<(usize, bool)>,
) -> bool {
    if fields.is_null() || depth > FIELD_DEPTH {
        return false;
    }
    (0..unsafe { CGPDFArray::count(fields) }).any(|i| {
        let mut field: CGPDFDictionaryRef = std::ptr::null_mut();
        if !unsafe { CGPDFArray::dictionary(fields, i, &mut field) } || field.is_null() {
            return false;
        }
        let is_sig = match cg_name(field, c"FT") {
            Some(kind) => kind == "Sig",
            None => parent_is_sig,
        };
        // Looked at once as a signature field and once as another kind at
        // most: a malformed list may name a field before the parent that
        // gives it its kind.
        if !seen.insert((field as usize, is_sig)) {
            return false;
        }
        (is_sig && cg_has(field, c"V"))
            || cg_array(field, c"Kids")
                .is_some_and(|kids| holds_signature(kids, is_sig, depth + 1, seen))
    })
}

fn cg_string(dict: CGPDFDictionaryRef, name: &CStr) -> Option<CGPDFStringRef> {
    let mut out: CGPDFStringRef = std::ptr::null_mut();
    (!dict.is_null() && unsafe { CGPDFDictionary::string(dict, key(name), &mut out) })
        .then_some(out)
}

fn cg_text(dict: CGPDFDictionaryRef, name: &CStr) -> Option<String> {
    let s = cg_string(dict, name)?;
    unsafe { CGPDFString::text_string(s) }.map(|s| s.to_string())
}

/// A string's own bytes, as a date is written.
fn cg_raw(dict: CGPDFDictionaryRef, name: &CStr) -> Option<String> {
    let s = cg_string(dict, name)?;
    let (ptr, len) = unsafe { (CGPDFString::byte_ptr(s), CGPDFString::length(s)) };
    if ptr.is_null() {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    std::str::from_utf8(bytes).ok().map(str::to_string)
}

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

    fn page_turn(&self, index: usize) -> u16 {
        unsafe { self.0.pageAtIndex(index) }
            .map(|page| unsafe { page.rotation() }.rem_euclid(360) as u16)
            .unwrap_or(0)
    }

    fn page_pictures(&self, index: usize) -> usize {
        let Some(page) = (unsafe { self.0.pageAtIndex(index) }) else {
            return 0;
        };
        let Some(cg) = (unsafe { page.pageRef() }) else {
            return 0;
        };
        let dict = CGPDFPage::dictionary(Some(&cg));
        let mut tally = Pictures {
            count: 0,
            seen: std::collections::HashSet::new(),
            depth: 0,
        };
        if let Some(resources) = cg_dictionary(dict, c"Resources") {
            count_pictures(resources, &mut tally);
        }
        tally.count
    }

    fn page_links(&self, index: usize) -> Vec<Link> {
        let Some(page) = (unsafe { self.0.pageAtIndex(index) }) else {
            return Vec::new();
        };
        unsafe { page.annotations() }
            .iter()
            .filter(|a| is(&annotation_type(a), unsafe { PDFAnnotationSubtypeLink }))
            .filter_map(|a| {
                let target = unsafe { a.URL() }
                    .and_then(|u| u.absoluteString())
                    .map(|s| s.to_string())?;
                let text = unsafe { page.selectionForRect(a.bounds()) }
                    .and_then(|s| unsafe { s.string() })
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                Some(Link { text, target })
            })
            .collect()
    }

    fn fields(&self) -> Vec<Field> {
        let mut out: Vec<Field> = Vec::new();
        for (page, w) in widgets(&self.0) {
            let Some(name) = unsafe { w.fieldName() }.map(|n| n.to_string()) else {
                continue;
            };
            let kind = widget_kind(&w);
            let at = match out.iter().position(|f| f.name == name) {
                Some(at) => at,
                None => {
                    out.push(Field {
                        name,
                        kind,
                        value: String::new(),
                        options: Vec::new(),
                        page: page + 1,
                        read_only: false,
                    });
                    out.len() - 1
                }
            };
            let field = &mut out[at];
            field.read_only |= unsafe { w.isReadOnly() };
            match kind {
                FieldKind::Text => field.value = text(unsafe { w.widgetStringValue() }),
                FieldKind::Checkbox => {
                    field.value = if is_on(&w) { "checked" } else { "unchecked" }.into();
                }
                FieldKind::Radio => {
                    let option = unsafe { w.buttonWidgetStateString() }.to_string();
                    if is_on(&w) {
                        field.value = option.clone();
                    }
                    if !field.options.contains(&option) {
                        field.options.push(option);
                    }
                }
                FieldKind::Choice => {
                    field.value = text(unsafe { w.widgetStringValue() });
                    field.options = unsafe { w.choices() }
                        .map(|c| c.iter().map(|s| s.to_string()).collect())
                        .unwrap_or_default();
                }
                FieldKind::Signature | FieldKind::Button => {}
            }
        }
        out
    }

    fn marks(&self) -> Vec<Mark> {
        pages(&self.0)
            .iter()
            .enumerate()
            .flat_map(|(i, page)| {
                marks_on(page)
                    .into_iter()
                    .map(|a| {
                        let pdf_name = annotation_type(&a)
                            .to_string()
                            .trim_start_matches('/')
                            .to_string();
                        let covers =
                            if matches!(pdf_name.as_str(), "Highlight" | "Underline" | "StrikeOut")
                            {
                                unsafe { page.selectionForRect(a.bounds()) }
                                    .and_then(|s| unsafe { s.string() })
                                    .map(|s| {
                                        s.to_string()
                                            .split_whitespace()
                                            .collect::<Vec<_>>()
                                            .join(" ")
                                    })
                                    .unwrap_or_default()
                            } else {
                                String::new()
                            };
                        Mark {
                            page: i + 1,
                            kind: mark_kind(&pdf_name),
                            text: text(unsafe { a.contents() }),
                            covers,
                            author: text(unsafe { a.userName() }),
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn facts(&self) -> Facts {
        let d = &self.0;
        let restricted = unsafe {
            !(d.allowsPrinting()
                && d.allowsCopying()
                && d.allowsDocumentChanges()
                && d.allowsDocumentAssembly()
                && d.allowsContentAccessibility()
                && d.allowsCommenting()
                && d.allowsFormFieldEntry())
        };
        let mut facts = Facts {
            protected: unsafe { d.isEncrypted() } && restricted,
            ..Facts::default()
        };
        let Some(cg) = (unsafe { d.documentRef() }) else {
            return facts;
        };
        let catalog = CGPDFDocument::catalog(Some(&cg));
        let form = cg_dictionary(catalog, c"AcroForm");
        // Bit 1 of SigFlags only says a signature field exists, and most
        // fillable forms have an empty one; /Perms may hold only a
        // reader's usage rights. Signed is a signature that is there.
        let append_only = form
            .and_then(|f| cg_integer(f, c"SigFlags"))
            .is_some_and(|flags| flags & 2 == 2);
        let certified = cg_dictionary(catalog, c"Perms").is_some_and(|p| cg_has(p, c"DocMDP"));
        let signed_field = form
            .and_then(|f| cg_array(f, c"Fields"))
            .is_some_and(|fields| {
                holds_signature(fields, false, 0, &mut std::collections::HashSet::new())
            });
        facts.signed = append_only || certified || signed_field;
        facts.attachments = cg_has(catalog, c"AF")
            || cg_dictionary(catalog, c"Names").is_some_and(|n| cg_has(n, c"EmbeddedFiles"))
            || pages(d).iter().any(|page| {
                unsafe { page.annotations() }.iter().any(|a| {
                    annotation_type(&a).to_string().trim_start_matches('/') == "FileAttachment"
                })
            });
        facts.xml_form = form.is_some_and(|f| cg_has(f, c"XFA"));
        facts.lang = cg_text(catalog, c"Lang").filter(|l| !l.trim().is_empty());
        let info = CGPDFDocument::info(Some(&cg));
        for (name, key) in [("Creator", c"Creator"), ("Producer", c"Producer")] {
            if let Some(v) = cg_text(info, key) {
                facts.details.push((name.into(), v));
            }
        }
        if let Some(v) = cg_raw(info, c"CreationDate") {
            facts.details.push(("CreationDate".into(), v));
        }
        facts
    }
}

fn unchanged(why: impl Into<String>) -> PdfError {
    PdfError::Unchanged(why.into())
}

/// Where the first place `phrase` appears on `page` is, and every line
/// of every place it appears.
fn found_on(doc: &PDFDocument, page: &PDFPage, phrase: &str) -> Vec<Vec<NSRect>> {
    let found = unsafe {
        doc.findString_withOptions(
            &NSString::from_str(phrase),
            NSStringCompareOptions::LiteralSearch,
        )
    };
    found
        .iter()
        .filter(|s| unsafe { s.pages() }.iter().any(|p| std::ptr::eq(&*p, page)))
        .map(|s| {
            unsafe { s.selectionsByLine() }
                .iter()
                .map(|line| unsafe { line.boundsForPage(page) })
                .filter(|r| r.size.width > 0.0 && r.size.height > 0.0)
                .collect()
        })
        .filter(|lines: &Vec<NSRect>| !lines.is_empty())
        .collect()
}

fn highlight(page: &PDFPage, line: NSRect) {
    let a = unsafe {
        PDFAnnotation::initWithBounds_forType_withProperties(
            PDFAnnotation::alloc(),
            line,
            PDFAnnotationSubtypeHighlight,
            None,
        )
    };
    let (w, h) = (line.size.width, line.size.height);
    let corners = [
        NSPoint::new(0.0, h),
        NSPoint::new(w, h),
        NSPoint::new(0.0, 0.0),
        NSPoint::new(w, 0.0),
    ]
    .map(|p| unsafe { NSValue::valueWithPoint(p) });
    unsafe {
        a.setQuadrilateralPoints(Some(&NSArray::from_retained_slice(&corners)));
        a.setColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 0.9, 0.2, 1.0,
        ));
        a.setUserName(None);
        page.addAnnotation(&a);
    }
}

fn note(page: &PDFPage, text: &str, beside: Option<NSRect>) {
    const SIZE: f64 = 20.0;
    let crop = unsafe { page.boundsForBox(PDFDisplayBox::CropBox) };
    let (x, y) = match beside {
        Some(r) => (
            r.origin.x + r.size.width + 4.0,
            r.origin.y + r.size.height - SIZE,
        ),
        None => (
            crop.origin.x + crop.size.width - SIZE - 16.0,
            crop.origin.y + crop.size.height - SIZE - 16.0,
        ),
    };
    let x = x.clamp(crop.origin.x, crop.origin.x + crop.size.width - SIZE);
    let y = y.clamp(crop.origin.y, crop.origin.y + crop.size.height - SIZE);
    let a = unsafe {
        PDFAnnotation::initWithBounds_forType_withProperties(
            PDFAnnotation::alloc(),
            NSRect::new(NSPoint::new(x, y), NSSize::new(SIZE, SIZE)),
            PDFAnnotationSubtypeText,
            None,
        )
    };
    unsafe {
        a.setContents(Some(&NSString::from_str(text)));
        a.setIconType(PDFTextAnnotationIconType::Comment);
        a.setColor(&NSColor::colorWithSRGBRed_green_blue_alpha(
            1.0, 0.85, 0.2, 1.0,
        ));
        a.setUserName(None);
        page.addAnnotation(&a);
    }
}

fn fill(doc: &PDFDocument, field: &str, value: &FillValue) -> Result<(), PdfError> {
    let group: Vec<_> = widgets(doc)
        .into_iter()
        .map(|(_, w)| w)
        .filter(|w| unsafe { w.fieldName() }.is_some_and(|n| n.to_string() == field))
        .collect();
    if group.is_empty() {
        return Err(unchanged(format!("the field \"{field}\" was not found")));
    }
    // A radio group: turning a button off clears the group's choice, so
    // the others go off first and the chosen one goes on last.
    if let FillValue::Choose(option) = value
        && group.iter().all(|w| widget_kind(w) == FieldKind::Radio)
    {
        let mine =
            |w: &PDFAnnotation| unsafe { w.buttonWidgetStateString() }.to_string() == *option;
        if !group.iter().any(|w| mine(w)) {
            return Err(unchanged(format!(
                "the field \"{field}\" has no option \"{option}\""
            )));
        }
        for w in group.iter().filter(|w| !mine(w)) {
            unsafe { w.setButtonWidgetState(PDFWidgetCellState::OffState) };
        }
        for w in group.iter().filter(|w| mine(w)) {
            unsafe { w.setButtonWidgetState(PDFWidgetCellState::OnState) };
        }
        return Ok(());
    }
    for w in &group {
        unsafe {
            match value {
                FillValue::Text(t) => w.setWidgetStringValue(Some(&NSString::from_str(t))),
                FillValue::Check(on) => w.setButtonWidgetState(if *on {
                    PDFWidgetCellState::OnState
                } else {
                    PDFWidgetCellState::OffState
                }),
                FillValue::Choose(option) => {
                    w.setWidgetStringValue(Some(&NSString::from_str(option)))
                }
            }
        }
    }
    Ok(())
}

fn build(plan: &Build) -> Result<Vec<u8>, PdfError> {
    let docs = plan
        .sources
        .iter()
        .map(|p| open_document(p))
        .collect::<Result<Vec<_>, _>>()?;
    let base = docs
        .first()
        .ok_or_else(|| unchanged("there is nothing to build from"))?;
    let base_pages = pages(base);
    let page = |i: usize| {
        base_pages
            .get(i)
            .cloned()
            .ok_or_else(|| unchanged(format!("there is no page {}", i + 1)))
    };

    for f in &plan.fills {
        fill(base, &f.field, &f.value)?;
    }

    let all_marks: Vec<(Retained<PDFPage>, Retained<PDFAnnotation>)> = base_pages
        .iter()
        .flat_map(|p| {
            marks_on(p)
                .into_iter()
                .map(|a| (p.clone(), a))
                .collect::<Vec<_>>()
        })
        .collect();
    for &i in &plan.remove {
        let (p, a) = all_marks
            .get(i)
            .ok_or_else(|| unchanged(format!("there is no annotation {}", i + 1)))?;
        unsafe {
            if let Some(popup) = a.popup() {
                p.removeAnnotation(&popup);
            }
            p.removeAnnotation(a);
        }
    }

    for h in &plan.highlights {
        let p = page(h.page)?;
        let found = found_on(base, &p, &h.phrase);
        if found.is_empty() {
            return Err(unchanged(format!(
                "the words to highlight were not found on page {}",
                h.page + 1
            )));
        }
        for line in found.into_iter().flatten() {
            highlight(&p, line);
        }
    }

    for n in &plan.notes {
        let p = page(n.page)?;
        let beside = if n.near.is_empty() {
            None
        } else {
            let first = found_on(base, &p, &n.near).into_iter().next();
            Some(
                first
                    .and_then(|lines| lines.last().copied())
                    .ok_or_else(|| {
                        unchanged(format!(
                            "the words for the note were not found on page {}",
                            n.page + 1
                        ))
                    })?,
            )
        };
        note(&p, &n.text, beside);
    }

    // The pages in their new order: the first source's own pages stay
    // the same objects, so its bookmarks and form keep pointing at them;
    // pages from the other sources come in as copies.
    let wanted: Vec<Retained<PDFPage>> = plan
        .pages
        .iter()
        .map(|t| {
            let source = docs
                .get(t.source)
                .ok_or_else(|| unchanged("a page names a file that is not among the sources"))?;
            let p = unsafe { source.pageAtIndex(t.page) }
                .ok_or_else(|| unchanged(format!("there is no page {}", t.page + 1)))?;
            let p: Retained<PDFPage> = if t.source == 0 {
                p
            } else {
                unsafe { msg_send![&*p, copy] }
            };
            unsafe { p.setRotation((p.rotation() + t.turn as NSInteger).rem_euclid(360)) };
            Ok(p)
        })
        .collect::<Result<_, PdfError>>()?;
    let own = |p: &PDFPage| base_pages.iter().any(|b| std::ptr::eq(&**b, p));
    for i in (0..unsafe { base.pageCount() }).rev() {
        let p = unsafe { base.pageAtIndex(i) }.ok_or_else(|| unchanged("a page went missing"))?;
        if !wanted.iter().any(|w| std::ptr::eq(&**w, &*p)) {
            unsafe { base.removePageAtIndex(i) };
        }
    }
    for (i, p) in wanted.iter().enumerate() {
        if own(p) {
            let at = unsafe { base.indexForPage(p) };
            if at != i {
                unsafe { base.exchangePageAtIndex_withPageAtIndex(i, at) };
            }
        } else {
            unsafe { base.insertPage_atIndex(p, i) };
        }
    }
    if unsafe { base.pageCount() } != wanted.len() {
        return Err(unchanged(
            "the pages did not come out in the planned number",
        ));
    }
    let data = unsafe { base.dataRepresentation() }
        .ok_or_else(|| unchanged("PDFKit could not save it"))?;
    Ok(data.to_vec())
}

use objc2_foundation::NSInteger;

#[async_trait]
impl Pdf for PdfKit {
    fn open(&self, path: &Path) -> Result<Box<dyn PdfDocument>, PdfError> {
        Ok(Box::new(Opened(open_document(path)?)))
    }

    async fn print(&self, html: String, paper: Paper) -> Result<Vec<u8>, String> {
        crate::pdf_print::html_to_pdf(&self.app, html, paper).await
    }

    fn build(&self, plan: &Build) -> Result<Vec<u8>, PdfError> {
        build(plan)
    }
}

#[cfg(test)]
mod tests;
