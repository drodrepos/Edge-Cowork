//! Delimited text: CSV and its relatives, with the delimiter found from
//! the file rather than assumed from its name.

use std::io::Read;
use std::path::Path;

use super::{OfficeError, Warnings};

/// The largest delimited file this module reads.
pub const MAX_CSV_BYTES: u64 = 64 * 1024 * 1024;

pub const NOT_UTF8: &str = "The file is not UTF-8 text; it was read as Windows-1252.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delimited {
    pub delimiter: char,
    pub rows: Vec<Vec<String>>,
    pub warnings: Warnings,
}

pub fn read(path: &Path) -> Result<Delimited, OfficeError> {
    let file = std::fs::File::open(path).map_err(|e| OfficeError::Unreadable(e.to_string()))?;
    let len = file
        .metadata()
        .map_err(|e| OfficeError::Unreadable(e.to_string()))?
        .len();
    if len > MAX_CSV_BYTES {
        return Err(OfficeError::TooLarge(format!(
            "the file is {} MB and the limit is {} MB",
            len / (1024 * 1024),
            MAX_CSV_BYTES / (1024 * 1024)
        )));
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(MAX_CSV_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|e| OfficeError::Unreadable(e.to_string()))?;
    parse(&bytes)
}

pub fn parse(bytes: &[u8]) -> Result<Delimited, OfficeError> {
    let mut warnings = Warnings::default();
    let text = decode(bytes, &mut warnings);
    let delimiter = detect_delimiter(&text);
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .flexible(true)
        .from_reader(text.as_bytes());
    let mut rows = Vec::new();
    for record in reader.records() {
        let record =
            record.map_err(|e| OfficeError::Unreadable(format!("malformed rows ({e})")))?;
        rows.push(record.iter().map(str::to_string).collect());
    }
    Ok(Delimited {
        delimiter: delimiter as char,
        rows,
        warnings,
    })
}

/// UTF-8 (with or without a byte-order mark), UTF-16 with one, or the
/// Windows-1252 that older spreadsheet exports use.
fn decode(bytes: &[u8], warnings: &mut Warnings) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, u16::from_le_bytes);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, u16::from_be_bytes);
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            warnings.note(NOT_UTF8);
            bytes.iter().map(|&b| windows_1252(b)).collect()
        }
    }
}

fn utf16(bytes: &[u8], from: fn([u8; 2]) -> u16) -> String {
    let units: Vec<u16> = bytes.chunks_exact(2).map(|c| from([c[0], c[1]])).collect();
    String::from_utf16_lossy(&units)
}

/// Windows-1252: Latin-1 with the 0x80–0x9F row filled in.
fn windows_1252(b: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž',
        '\u{8F}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}',
        'ž', 'Ÿ',
    ];
    match b {
        0x80..=0x9F => HIGH[(b - 0x80) as usize],
        _ => b as char,
    }
}

/// The delimiter that splits the first lines the same way each time,
/// else the one that appears most; a comma when nothing does.
fn detect_delimiter(text: &str) -> u8 {
    const CANDIDATES: [u8; 4] = *b",;\t|";
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(20)
        .collect();
    if lines.is_empty() {
        return b',';
    }
    let counts =
        |d: u8| -> Vec<usize> { lines.iter().map(|l| count_outside_quotes(l, d)).collect() };
    let mut best: Option<(bool, usize, u8)> = None;
    for d in CANDIDATES {
        let per_line = counts(d);
        let total: usize = per_line.iter().sum();
        if total == 0 {
            continue;
        }
        let consistent = per_line.iter().all(|&c| c == per_line[0]);
        let key = (consistent, total, d);
        if best.is_none_or(|b| (key.0, key.1) > (b.0, b.1)) {
            best = Some(key);
        }
    }
    best.map(|(_, _, d)| d).unwrap_or(b',')
}

fn count_outside_quotes(line: &str, d: u8) -> usize {
    let mut quoted = false;
    let mut n = 0;
    for b in line.bytes() {
        if b == b'"' {
            quoted = !quoted;
        } else if b == d && !quoted {
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delimiter_is_found_from_the_rows() {
        assert_eq!(parse(b"a,b,c\n1,2,3\n").unwrap().delimiter, ',');
        assert_eq!(parse(b"a;b;c\n1;2;3\n").unwrap().delimiter, ';');
        assert_eq!(parse(b"a\tb\tc\n1\t2\t3\n").unwrap().delimiter, '\t');
        assert_eq!(parse(b"a|b|c\n1|2|3\n").unwrap().delimiter, '|');
        assert_eq!(parse(b"just one column\nanother\n").unwrap().delimiter, ',');
        // A comma inside quotes does not count; the semicolons split
        // every line the same way.
        let d = parse(b"name;note\n\"Smith, J\";\"a, b, c\"\n").unwrap();
        assert_eq!(d.delimiter, ';');
        assert_eq!(d.rows[1], vec!["Smith, J", "a, b, c"]);
    }

    #[test]
    fn rows_keep_quotes_line_breaks_and_ragged_widths() {
        let d = parse(b"h1,h2\n\"multi\nline\",\"say \"\"hi\"\"\"\nonly\n").unwrap();
        assert_eq!(
            d.rows,
            vec![
                vec!["h1", "h2"],
                vec!["multi\nline", "say \"hi\""],
                vec!["only"],
            ]
        );
        assert!(d.warnings.as_slice().is_empty());
    }

    #[test]
    fn encodings_are_recognised_and_the_lossy_one_is_said() {
        let bom_utf8 = b"\xEF\xBB\xBFname,city\nJos\xC3\xA9,Z\xC3\xBCrich\n";
        assert_eq!(parse(bom_utf8).unwrap().rows[1], vec!["José", "Zürich"]);

        let latin: Vec<u8> = b"name;price\nJos\xE9;\x80 12\n".to_vec();
        let d = parse(&latin).unwrap();
        assert_eq!(d.rows[1], vec!["José", "€ 12"]);
        assert_eq!(d.warnings.as_slice(), &[NOT_UTF8]);

        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "a\tb\n1\t2\n".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let d = parse(&utf16).unwrap();
        assert_eq!((d.delimiter, d.rows.len()), ('\t', 2));
        assert_eq!(d.rows[1], vec!["1", "2"]);
    }
}
