//! The details a PDF carries about itself (its Info dictionary) and its
//! language, rewritten in a file the platform has just saved. The
//! platform's save puts its own name and the system's version in the
//! details and today's date as the creation date, and drops the
//! language; the core takes those back out, or puts the file's own back,
//! before anything is written.
//!
//! Only the layout the platform writes is taken: one cross-reference
//! table, a trailer naming the catalog and the details, and both as plain
//! objects. Anything else is refused rather than guessed at.

use std::collections::BTreeMap;

/// What to change in the details.
#[derive(Debug, Clone, Default)]
pub struct Details {
    /// Keys taken out.
    pub drop: Vec<String>,
    /// Keys given these texts, replacing what is there.
    pub set: Vec<(String, String)>,
    /// The document's language, set in the catalog when it has none.
    pub lang: Option<String>,
}

struct Entry {
    offset: usize,
    generation: u32,
    used: bool,
}

struct Layout {
    /// Where the cross-reference table starts: the body ends here.
    xref: usize,
    sections: Vec<(u32, u32)>,
    entries: Vec<Entry>,
    trailer: Vec<u8>,
    root: u32,
    info: u32,
}

const UNSUPPORTED: &str = "the saved file is not laid out the way this app expects";

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).rposition(|w| w == needle)
}

fn skip_space(b: &[u8], mut at: usize) -> usize {
    while at < b.len() && b[at].is_ascii_whitespace() {
        at += 1;
    }
    at
}

fn number(b: &[u8], at: usize) -> Option<(u64, usize)> {
    let end = at
        + b.get(at..)?
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
    let n = std::str::from_utf8(&b[at..end]).ok()?.parse().ok()?;
    Some((n, end))
}

/// The object number a trailer key points to: `/Root 12 0 R`.
fn reference(trailer: &[u8], key: &[u8]) -> Option<u32> {
    let mut from = 0;
    while let Some(at) = find(trailer, key, from) {
        let after = at + key.len();
        from = after;
        // A longer key that starts the same, such as /Rooted, is not it.
        if trailer.get(after).is_some_and(|c| !c.is_ascii_whitespace()) {
            continue;
        }
        let (n, end) = number(trailer, skip_space(trailer, after))?;
        let (_, end) = number(trailer, skip_space(trailer, end))?;
        if trailer.get(skip_space(trailer, end)) == Some(&b'R') {
            return u32::try_from(n).ok();
        }
    }
    None
}

fn layout(b: &[u8]) -> Result<Layout, String> {
    let sx = rfind(b, b"startxref").ok_or(UNSUPPORTED)?;
    if find(b, b"startxref", 0) != Some(sx) {
        // A file saved in steps has one table per step.
        return Err(UNSUPPORTED.into());
    }
    let (xref, _) = number(b, skip_space(b, sx + 9)).ok_or(UNSUPPORTED)?;
    let xref = usize::try_from(xref).map_err(|_| UNSUPPORTED)?;
    if !b.get(xref..).is_some_and(|r| r.starts_with(b"xref")) {
        return Err(UNSUPPORTED.into());
    }
    let mut at = xref + 4;
    let mut sections = Vec::new();
    let mut entries: BTreeMap<u32, Entry> = BTreeMap::new();
    loop {
        at = skip_space(b, at);
        if b.get(at..).is_some_and(|r| r.starts_with(b"trailer")) {
            break;
        }
        let (start, end) = number(b, at).ok_or(UNSUPPORTED)?;
        let (count, end) = number(b, skip_space(b, end)).ok_or(UNSUPPORTED)?;
        let (start, count) = (
            u32::try_from(start).map_err(|_| UNSUPPORTED)?,
            u32::try_from(count).map_err(|_| UNSUPPORTED)?,
        );
        sections.push((start, count));
        at = skip_space(b, end);
        for i in 0..count {
            let row = b.get(at..at + 20).ok_or(UNSUPPORTED)?;
            let text = std::str::from_utf8(&row[..18]).map_err(|_| UNSUPPORTED)?;
            let offset = text[..10].parse().map_err(|_| UNSUPPORTED)?;
            let generation = text[11..16].parse().map_err(|_| UNSUPPORTED)?;
            let used = match row[17] {
                b'n' => true,
                b'f' => false,
                _ => return Err(UNSUPPORTED.into()),
            };
            entries.insert(
                start + i,
                Entry {
                    offset,
                    generation,
                    used,
                },
            );
            at += 20;
        }
    }
    let trailer = b[at + 7..sx].to_vec();
    if find(&trailer, b"/Prev", 0).is_some() || find(&trailer, b"/Encrypt", 0).is_some() {
        return Err(UNSUPPORTED.into());
    }
    let root = reference(&trailer, b"/Root").ok_or(UNSUPPORTED)?;
    let info = reference(&trailer, b"/Info").ok_or(UNSUPPORTED)?;
    let dense: Vec<Entry> = {
        let size = sections.iter().map(|(s, c)| s + c).max().unwrap_or(0);
        (0..size)
            .map(|n| {
                entries.remove(&n).unwrap_or(Entry {
                    offset: 0,
                    generation: 65535,
                    used: false,
                })
            })
            .collect()
    };
    Ok(Layout {
        xref,
        sections,
        entries: dense,
        trailer,
        root,
        info,
    })
}

/// Where the object's dictionary sits: after `n 0 obj`, before `endobj`.
fn object_body(b: &[u8], l: &Layout, n: u32) -> Result<std::ops::Range<usize>, String> {
    let entry = l
        .entries
        .get(n as usize)
        .filter(|e| e.used)
        .ok_or(UNSUPPORTED)?;
    let head = format!("{n} {} obj", entry.generation);
    if !b
        .get(entry.offset..)
        .is_some_and(|r| r.starts_with(head.as_bytes()))
    {
        return Err(UNSUPPORTED.into());
    }
    let start = entry.offset + head.len();
    let end = find(b, b"endobj", start)
        .filter(|&e| e <= l.xref)
        .ok_or(UNSUPPORTED)?;
    Ok(start..end)
}

/// The end of the value that starts at `at`: a string, a hex string, a
/// dictionary, an array, or a single token.
fn value_end(b: &[u8], at: usize) -> Option<usize> {
    match b.get(at)? {
        b'(' => {
            let (mut depth, mut i) = (0usize, at);
            while i < b.len() {
                match b[i] {
                    b'\\' => i += 1,
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i + 1);
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            None
        }
        b'<' if b.get(at + 1) == Some(&b'<') => nested(b, at, b"<<", b">>"),
        b'<' => find(b, b">", at).map(|e| e + 1),
        b'[' => nested(b, at, b"[", b"]"),
        _ => {
            let len = b[at + 1..]
                .iter()
                .take_while(|c| !c.is_ascii_whitespace() && !b"/<>[]()".contains(c))
                .count();
            Some(at + 1 + len)
        }
    }
}

fn nested(b: &[u8], at: usize, open: &[u8], close: &[u8]) -> Option<usize> {
    let (mut depth, mut i) = (0usize, at);
    while i < b.len() {
        let hex = b[i] == b'<' && b.get(i + 1) != Some(&b'<');
        if b[i] == b'(' || hex {
            i = value_end(b, i)?;
            continue;
        }
        if b[i..].starts_with(open) {
            depth += 1;
            i += open.len();
        } else if b[i..].starts_with(close) {
            depth -= 1;
            i += close.len();
            if depth == 0 {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

/// The entries of a flat dictionary, in order: each key without its
/// slash, and the value's bytes as written.
pub(crate) fn entries(dict: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut at = skip_space(dict, 0);
    if !dict[at..].starts_with(b"<<") {
        return Err(UNSUPPORTED.into());
    }
    at += 2;
    let mut out = Vec::new();
    loop {
        at = skip_space(dict, at);
        if dict[at..].starts_with(b">>") {
            return Ok(out);
        }
        if dict.get(at) != Some(&b'/') {
            return Err(UNSUPPORTED.into());
        }
        let key_end = value_end(dict, at).ok_or(UNSUPPORTED)?;
        let key = String::from_utf8_lossy(&dict[at + 1..key_end]).into_owned();
        let v = skip_space(dict, key_end);
        let mut v_end = value_end(dict, v).ok_or(UNSUPPORTED)?;
        // A reference, `12 0 R`, is three tokens.
        if dict[v..v_end].iter().all(u8::is_ascii_digit)
            && let Some((_, g_end)) = number(dict, skip_space(dict, v_end))
            && dict.get(skip_space(dict, g_end)) == Some(&b'R')
        {
            v_end = skip_space(dict, g_end) + 1;
        }
        out.push((key, dict[v..v_end].to_vec()));
        at = v_end;
    }
}

/// `text` as a PDF text string: literal when it is plain ASCII, else
/// UTF-16 with its byte-order mark, in hex.
pub(crate) fn pdf_text(text: &str) -> String {
    if text.chars().all(|c| (' '..='~').contains(&c)) {
        let escaped = text
            .replace('\\', "\\\\")
            .replace('(', "\\(")
            .replace(')', "\\)");
        format!("({escaped})")
    } else {
        let mut hex = String::from("<FEFF");
        for unit in text.encode_utf16() {
            hex.push_str(&format!("{unit:04X}"));
        }
        hex.push('>');
        hex
    }
}

/// The text a PDF string holds, for the ones this app writes and reads
/// back: literal with escapes, or hex UTF-16 with its mark.
pub(crate) fn text_of(value: &[u8]) -> Option<String> {
    match value.first()? {
        b'(' => {
            let inner = &value[1..value.len() - 1];
            let mut out = Vec::new();
            let mut i = 0;
            while i < inner.len() {
                if inner[i] == b'\\' && i + 1 < inner.len() {
                    i += 1;
                    out.push(match inner[i] {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        c => c,
                    });
                } else {
                    out.push(inner[i]);
                }
                i += 1;
            }
            Some(String::from_utf8_lossy(&out).into_owned())
        }
        b'<' => {
            let hex: String = std::str::from_utf8(&value[1..value.len() - 1])
                .ok()?
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            let bytes: Vec<u8> = (0..hex.len() / 2)
                .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16))
                .collect::<Result<_, _>>()
                .ok()?;
            let units: Vec<u16> = bytes
                .strip_prefix(&[0xFE, 0xFF])?
                .chunks(2)
                .map(|c| u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)]))
                .collect();
            String::from_utf16(&units).ok()
        }
        _ => None,
    }
}

/// The file's details as it holds them: each key and its text.
pub fn details_of(bytes: &[u8]) -> Result<Vec<(String, String)>, String> {
    let l = layout(bytes)?;
    let body = object_body(bytes, &l, l.info)?;
    Ok(entries(&bytes[body])?
        .into_iter()
        .map(|(k, v)| {
            let text = text_of(&v).unwrap_or_else(|| String::from_utf8_lossy(&v).into_owned());
            (k, text)
        })
        .collect())
}

/// `bytes` with the details and the language changed as `d` says, and
/// the cross-reference table written again to match.
pub fn with_details(bytes: &[u8], d: &Details) -> Result<Vec<u8>, String> {
    let l = layout(bytes)?;
    let info = object_body(bytes, &l, l.info)?;
    let root = object_body(bytes, &l, l.root)?;

    let mut kept: Vec<(String, Vec<u8>)> = entries(&bytes[info.clone()])?
        .into_iter()
        .filter(|(k, _)| !d.drop.contains(k) && !d.set.iter().any(|(s, _)| s == k))
        .collect();
    kept.extend(
        d.set
            .iter()
            .map(|(k, v)| (k.clone(), pdf_text(v).into_bytes())),
    );
    let mut info_body = b"\n<<".to_vec();
    for (k, v) in &kept {
        info_body.extend_from_slice(format!(" /{k} ").as_bytes());
        info_body.extend_from_slice(v);
    }
    info_body.extend_from_slice(b" >>\n");

    let mut changes = vec![(info.clone(), info_body)];
    if let Some(lang) = &d.lang {
        let catalog = &bytes[root.clone()];
        let has_lang = entries(catalog)?.iter().any(|(k, _)| k == "Lang");
        if !has_lang {
            let close = rfind(catalog, b">>").ok_or(UNSUPPORTED)?;
            let mut body = catalog[..close].to_vec();
            body.extend_from_slice(format!(" /Lang {} ", pdf_text(lang)).as_bytes());
            body.extend_from_slice(&catalog[close..]);
            changes.push((root.clone(), body));
        }
    }
    changes.sort_by_key(|(r, _)| r.start);

    let mut out = Vec::with_capacity(bytes.len() + 256);
    let mut shifts: Vec<(usize, isize)> = Vec::new();
    let mut at = 0;
    for (range, body) in &changes {
        out.extend_from_slice(&bytes[at..range.start]);
        out.extend_from_slice(body);
        shifts.push((range.start, body.len() as isize - range.len() as isize));
        at = range.end;
    }
    out.extend_from_slice(&bytes[at..l.xref]);
    let moved = |offset: usize| -> usize {
        let delta: isize = shifts
            .iter()
            .filter(|(start, _)| *start < offset)
            .map(|(_, d)| d)
            .sum();
        offset.saturating_add_signed(delta)
    };

    let xref = out.len();
    out.extend_from_slice(b"xref\n");
    for &(start, count) in &l.sections {
        out.extend_from_slice(format!("{start} {count}\n").as_bytes());
        for n in start..start + count {
            let e = &l.entries[n as usize];
            let row = if e.used {
                format!("{:010} {:05} n \n", moved(e.offset), e.generation)
            } else {
                format!("{:010} {:05} f \n", e.offset, e.generation)
            };
            out.extend_from_slice(row.as_bytes());
        }
    }
    out.extend_from_slice(b"trailer");
    out.extend_from_slice(&l.trailer);
    out.extend_from_slice(format!("startxref\n{xref}\n%%EOF\n").as_bytes());
    Ok(out)
}

/// A PDF laid out as the platform saves one, for tests: plain objects,
/// one table, the catalog and the details named in the trailer. `extra`
/// is written as a comment line after the header.
#[cfg(test)]
pub(crate) fn platform_like(
    extra: &str,
    pages: usize,
    details: &[(&str, &str)],
    catalog_extra: &str,
) -> Vec<u8> {
    let mut objects: Vec<String> = Vec::new();
    let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 4 + i)).collect();
    objects.push(format!("<< /Type /Catalog /Pages 2 0 R{catalog_extra} >>"));
    objects.push(format!(
        "<< /Type /Pages /Kids [{}] /Count {pages} >>",
        kids.join(" ")
    ));
    let info: Vec<String> = details
        .iter()
        .map(|(k, v)| format!("/{k} {}", pdf_text(v)))
        .collect();
    objects.push(format!("<< {} >>", info.join(" ")));
    for _ in 0..pages {
        objects.push("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".into());
    }
    let mut out = format!("%PDF-1.3\n%{extra}\n").into_bytes();
    let mut offsets = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info 3 0 R /ID [ <00> <00> ] >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every used row of the table points at its object's header, and the
    /// table is where the file says it is.
    fn assert_consistent(b: &[u8]) {
        let l = layout(b).expect("readable layout");
        for (n, e) in l.entries.iter().enumerate() {
            if e.used {
                let head = format!("{n} {} obj", e.generation);
                assert!(
                    b[e.offset..].starts_with(head.as_bytes()),
                    "object {n} is not at {}",
                    e.offset
                );
            }
        }
    }

    fn saved() -> Vec<u8> {
        platform_like(
            "{}",
            2,
            &[
                (
                    "Producer",
                    "macOS Version 26.7.1 (Build 25G241) Quartz PDFContext",
                ),
                ("Creator", "Edge Cowork"),
                ("Title", "Board pack"),
                ("CreationDate", "D:20260930171527Z00'00'"),
                ("ModDate", "D:20260930171527Z00'00'"),
            ],
            "",
        )
    }

    #[test]
    fn a_new_file_names_no_program_and_no_system() {
        let d = Details {
            drop: vec!["Producer".into(), "Creator".into()],
            ..Details::default()
        };
        let out = with_details(&saved(), &d).unwrap();
        assert_consistent(&out);
        let got = details_of(&out).unwrap();
        let keys: Vec<&str> = got.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["Title", "CreationDate", "ModDate"]);
        let text = String::from_utf8_lossy(&out);
        assert!(!text.contains("Quartz"), "{text}");
        assert!(!text.contains("Edge Cowork"), "{text}");
        assert!(!text.contains("25G241"), "{text}");
    }

    #[test]
    fn an_edited_file_gets_its_own_details_and_language_back() {
        let d = Details {
            drop: vec!["Producer".into(), "Creator".into(), "CreationDate".into()],
            set: vec![
                ("Producer".into(), "Acrobat (Paper) Maker \\ 9".into()),
                ("Creator".into(), "Rédacteur".into()),
                ("CreationDate".into(), "D:20200101120000Z".into()),
            ],
            lang: Some("fr-CA".into()),
        };
        let out = with_details(&saved(), &d).unwrap();
        assert_consistent(&out);
        let got: BTreeMap<String, String> = details_of(&out).unwrap().into_iter().collect();
        assert_eq!(got["Producer"], "Acrobat (Paper) Maker \\ 9");
        assert_eq!(got["Creator"], "Rédacteur");
        assert_eq!(got["CreationDate"], "D:20200101120000Z");
        assert_eq!(got["Title"], "Board pack");
        assert_eq!(got["ModDate"], "D:20260930171527Z00'00'");
        let l = layout(&out).unwrap();
        let catalog = object_body(&out, &l, l.root).unwrap();
        let catalog = entries(&out[catalog]).unwrap();
        let lang = catalog.iter().find(|(k, _)| k == "Lang").unwrap();
        assert_eq!(text_of(&lang.1).unwrap(), "fr-CA");
    }

    #[test]
    fn a_language_already_there_is_left_alone() {
        let b = platform_like("{}", 1, &[("Producer", "Quartz")], " /Lang (en-GB)");
        let d = Details {
            lang: Some("fr-CA".into()),
            ..Details::default()
        };
        let out = with_details(&b, &d).unwrap();
        assert_consistent(&out);
        let text = String::from_utf8_lossy(&out);
        assert_eq!(text.matches("/Lang").count(), 1, "{text}");
        assert!(text.contains("/Lang (en-GB)"), "{text}");
    }

    #[test]
    fn other_layouts_are_refused_not_guessed_at() {
        let mut stepped = saved();
        stepped.extend_from_slice(b"1 0 obj\n<< >>\nendobj\nxref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 1 /Root 1 0 R /Info 3 0 R /Prev 9 >>\nstartxref\n0\n%%EOF\n");
        assert_eq!(
            with_details(&stepped, &Details::default()).unwrap_err(),
            UNSUPPORTED
        );
        let streamed = b"%PDF-1.5\n1 0 obj\n<< /Type /XRef >>\nstream\nendstream\nendobj\nstartxref\n9\n%%EOF\n";
        assert!(with_details(streamed, &Details::default()).is_err());
        assert!(with_details(b"not a pdf", &Details::default()).is_err());
    }

    #[test]
    fn nested_values_and_names_that_start_alike_are_read_whole() {
        let dict = b"<< /Title (a (nested) \\) paren) /Trapped /False /Custom << /A [1 (x]) 2] >> /T <FEFF00E9> /Pages 12 0 R /Count 3 >>";
        let got = entries(dict).unwrap();
        let keys: Vec<&str> = got.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["Title", "Trapped", "Custom", "T", "Pages", "Count"]);
        assert_eq!(got[4].1, b"12 0 R");
        assert_eq!(got[5].1, b"3");
        assert_eq!(text_of(&got[0].1).unwrap(), "a (nested) ) paren");
        assert_eq!(text_of(&got[3].1).unwrap(), "é");
        assert_eq!(reference(b" /Rooted 5 0 R /Root 7 0 R", b"/Root"), Some(7));
    }
}
