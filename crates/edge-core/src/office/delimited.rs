//! Delimited text: CSV and its relatives, with the delimiter found from
//! the file rather than assumed from its name. Rows stream one at a
//! time, so a large export costs the reader one row of memory, not the
//! whole file.

use std::io::{Cursor, Read};
use std::path::Path;

use super::{OfficeError, Warnings};

/// The largest delimited file this module reads.
pub const MAX_CSV_BYTES: u64 = 64 * 1024 * 1024;
/// How much of the file decides the encoding and the delimiter.
const SAMPLE_BYTES: usize = 64 * 1024;

pub const NOT_UTF8: &str = "The file is not UTF-8 text; it was read as Windows-1252.";
pub const REPLACED: &str = "Some characters could not be decoded and were replaced.";

/// A whole delimited file, for callers that want every row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delimited {
    pub delimiter: char,
    pub rows: Vec<Vec<String>>,
    pub warnings: Warnings,
}

/// Rows of a delimited file, one at a time.
pub struct Reader {
    csv: csv::Reader<Box<dyn Read + Send>>,
    record: csv::ByteRecord,
    decoder: Decoder,
    pub delimiter: char,
    pub warnings: Warnings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decoder {
    Utf8,
    Windows1252,
}

impl Reader {
    pub fn open(path: &Path) -> Result<Self, OfficeError> {
        let mut file =
            std::fs::File::open(path).map_err(|e| OfficeError::Unreadable(e.to_string()))?;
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
        let mut sample = vec![0u8; SAMPLE_BYTES.min(len as usize)];
        file.read_exact(&mut sample)
            .map_err(|e| OfficeError::Unreadable(e.to_string()))?;
        Self::build(sample, Box::new(file))
    }

    /// A reader over bytes already in memory, for tests.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, OfficeError> {
        let split = SAMPLE_BYTES.min(bytes.len());
        Self::build(
            bytes[..split].to_vec(),
            Box::new(Cursor::new(bytes[split..].to_vec())),
        )
    }

    /// The sample decides everything up front: a UTF-16 file is decoded
    /// whole (they are small exports, never the large ones); anything
    /// else streams, decoded field by field.
    fn build(mut sample: Vec<u8>, rest: Box<dyn Read + Send>) -> Result<Self, OfficeError> {
        let mut warnings = Warnings::default();
        let (decoder, stream): (Decoder, Box<dyn Read + Send>) =
            if sample.starts_with(&[0xFF, 0xFE]) || sample.starts_with(&[0xFE, 0xFF]) {
                let big_endian = sample[0] == 0xFE;
                let mut all = sample.split_off(2);
                rest.take(MAX_CSV_BYTES)
                    .read_to_end(&mut all)
                    .map_err(|e| OfficeError::Unreadable(e.to_string()))?;
                let units: Vec<u16> = all
                    .chunks_exact(2)
                    .map(|c| {
                        if big_endian {
                            u16::from_be_bytes([c[0], c[1]])
                        } else {
                            u16::from_le_bytes([c[0], c[1]])
                        }
                    })
                    .collect();
                let text = String::from_utf16_lossy(&units);
                sample = text.as_bytes()[..SAMPLE_BYTES.min(text.len())].to_vec();
                (Decoder::Utf8, Box::new(Cursor::new(text.into_bytes())))
            } else {
                if sample.starts_with(&[0xEF, 0xBB, 0xBF]) {
                    sample.drain(..3);
                }
                let decoder = if utf8_prefix(&sample) {
                    Decoder::Utf8
                } else {
                    warnings.note(NOT_UTF8);
                    Decoder::Windows1252
                };
                (decoder, Box::new(Cursor::new(sample.clone()).chain(rest)))
            };
        let delimiter = detect_delimiter(&String::from_utf8_lossy(&sample));
        let csv = csv::ReaderBuilder::new()
            .delimiter(delimiter)
            .has_headers(false)
            .flexible(true)
            .from_reader(stream);
        Ok(Self {
            csv,
            record: csv::ByteRecord::new(),
            decoder,
            delimiter: delimiter as char,
            warnings,
        })
    }

    /// The next row, or `None` at the end of the file.
    pub fn next_row(&mut self) -> Result<Option<Vec<String>>, OfficeError> {
        let more = self
            .csv
            .read_byte_record(&mut self.record)
            .map_err(|e| OfficeError::Unreadable(format!("malformed rows ({e})")))?;
        if !more {
            return Ok(None);
        }
        let mut row = Vec::with_capacity(self.record.len());
        for field in self.record.iter() {
            row.push(match self.decoder {
                Decoder::Utf8 => match String::from_utf8_lossy(field) {
                    std::borrow::Cow::Borrowed(s) => s.to_string(),
                    std::borrow::Cow::Owned(s) => {
                        self.warnings.note(REPLACED);
                        s
                    }
                },
                Decoder::Windows1252 => field.iter().map(|&b| windows_1252(b)).collect(),
            });
        }
        Ok(Some(row))
    }
}

/// Every row at once.
pub fn parse(bytes: &[u8]) -> Result<Delimited, OfficeError> {
    let mut reader = Reader::from_bytes(bytes)?;
    let mut rows = Vec::new();
    while let Some(row) = reader.next_row()? {
        rows.push(row);
    }
    Ok(Delimited {
        delimiter: reader.delimiter,
        rows,
        warnings: reader.warnings,
    })
}

/// Valid UTF-8, allowing a multibyte character cut off by the sample's
/// end.
fn utf8_prefix(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    }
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
    fn encodings_are_recognised_and_the_lossy_ones_are_said() {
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

        // Valid UTF-8 for the whole sample, one bad byte far past it:
        // the file streams as UTF-8 and the bad byte is replaced, said.
        let mut late: Vec<u8> = b"a,b\n".to_vec();
        for _ in 0..20_000 {
            late.extend_from_slice(b"fine,row\n");
        }
        late.extend_from_slice(b"bad,\xE9\n");
        let d = parse(&late).unwrap();
        assert_eq!(d.rows.len(), 20_002);
        assert_eq!(d.rows[20_001][1], "\u{FFFD}");
        assert_eq!(d.warnings.as_slice(), &[REPLACED]);
    }

    #[test]
    fn rows_stream_one_at_a_time() {
        let mut reader = Reader::from_bytes(b"a,b\n1,2\n3,4\n").unwrap();
        assert_eq!(
            reader.next_row().unwrap(),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(
            reader.next_row().unwrap(),
            Some(vec!["1".into(), "2".into()])
        );
        assert_eq!(
            reader.next_row().unwrap(),
            Some(vec!["3".into(), "4".into()])
        );
        assert_eq!(reader.next_row().unwrap(), None);
        assert_eq!(reader.next_row().unwrap(), None);
    }
}
