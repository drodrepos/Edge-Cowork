//! Delimited text: CSV and its relatives, with the delimiter found from
//! the file rather than assumed from its name. Rows stream one at a
//! time, so a large export costs the reader one row of memory, not the
//! whole file. The encoding is settled first by one pass over every
//! byte: a sample cannot tell UTF-8 from a file that turns Windows-1252
//! on row nine hundred, and one stray byte must not turn a UTF-8 file
//! into Windows-1252 either — a file that holds any valid multibyte
//! UTF-8 is UTF-8, with its stray bytes replaced and said.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use super::{OfficeError, Warnings};

/// The largest delimited file this module reads.
pub const MAX_CSV_BYTES: u64 = 64 * 1024 * 1024;
/// How much of the file decides the delimiter and the table's width.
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
    width_hint: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decoder {
    Utf8,
    /// UTF-8 with stray bytes, each replaced by U+FFFD.
    Utf8Lossy,
    Windows1252,
}

/// What one pass over the file's bytes found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Utf8Scan {
    /// Byte sequences that are not UTF-8.
    invalid: usize,
    /// Whether any valid multibyte UTF-8 character appeared.
    multibyte: bool,
}

impl Utf8Scan {
    /// The evidence decides: no bad bytes is UTF-8; bad bytes beside
    /// real UTF-8 characters is UTF-8 with strays; bad bytes and no
    /// UTF-8 character at all is Windows-1252.
    fn decoder(self) -> Decoder {
        match (self.invalid, self.multibyte) {
            (0, _) => Decoder::Utf8,
            (_, true) => Decoder::Utf8Lossy,
            (_, false) => Decoder::Windows1252,
        }
    }
}

impl Reader {
    pub fn open(path: &Path) -> Result<Self, OfficeError> {
        let unreadable = |e: std::io::Error| OfficeError::Unreadable(e.to_string());
        let mut file = std::fs::File::open(path).map_err(unreadable)?;
        let len = file.metadata().map_err(unreadable)?.len();
        if len > MAX_CSV_BYTES {
            return Err(OfficeError::TooLarge(format!(
                "the file is {} MB and the limit is {} MB",
                len / (1024 * 1024),
                MAX_CSV_BYTES / (1024 * 1024)
            )));
        }
        let mut head = [0u8; 3];
        let got = read_up_to(&mut file, &mut head).map_err(unreadable)?;
        let head = &head[..got];
        if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) {
            let mut all = Vec::with_capacity(len as usize);
            file.seek(SeekFrom::Start(0)).map_err(unreadable)?;
            file.read_to_end(&mut all).map_err(unreadable)?;
            return Self::from_bytes(&all);
        }
        let skip = if head.starts_with(&[0xEF, 0xBB, 0xBF]) {
            3
        } else {
            0
        };
        file.seek(SeekFrom::Start(skip)).map_err(unreadable)?;
        let decoder = scan_utf8(&mut file).map_err(unreadable)?.decoder();
        file.seek(SeekFrom::Start(skip)).map_err(unreadable)?;
        let mut sample = vec![0u8; SAMPLE_BYTES.min((len - skip) as usize)];
        file.read_exact(&mut sample).map_err(unreadable)?;
        let complete = sample.len() as u64 == len - skip;
        let stream: Box<dyn Read + Send> = Box::new(Cursor::new(sample.clone()).chain(file));
        Ok(Self::build(sample, complete, stream, decoder))
    }

    /// A reader over bytes already in memory: a UTF-16 file decoded
    /// whole, or a test's fixture.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, OfficeError> {
        let (decoder, bytes): (Decoder, Vec<u8>) =
            if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
                let big_endian = bytes[0] == 0xFE;
                let units: Vec<u16> = bytes[2..]
                    .chunks_exact(2)
                    .map(|c| {
                        if big_endian {
                            u16::from_be_bytes([c[0], c[1]])
                        } else {
                            u16::from_le_bytes([c[0], c[1]])
                        }
                    })
                    .collect();
                (Decoder::Utf8, String::from_utf16_lossy(&units).into_bytes())
            } else {
                let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
                let decoder = scan_utf8(&mut &body[..])
                    .expect("reading from memory cannot fail")
                    .decoder();
                (decoder, body.to_vec())
            };
        let sample = bytes[..SAMPLE_BYTES.min(bytes.len())].to_vec();
        let complete = sample.len() == bytes.len();
        Ok(Self::build(
            sample,
            complete,
            Box::new(Cursor::new(bytes)),
            decoder,
        ))
    }

    fn build(
        sample: Vec<u8>,
        complete: bool,
        stream: Box<dyn Read + Send>,
        decoder: Decoder,
    ) -> Self {
        let mut warnings = Warnings::default();
        match decoder {
            Decoder::Utf8 => {}
            Decoder::Utf8Lossy => warnings.note(REPLACED),
            Decoder::Windows1252 => warnings.note(NOT_UTF8),
        }
        let delimiter = detect_delimiter(&String::from_utf8_lossy(&sample));
        let width_hint = width_of_sample(&sample, delimiter, complete);
        let csv = csv::ReaderBuilder::new()
            .delimiter(delimiter)
            .has_headers(false)
            .flexible(true)
            .from_reader(stream);
        Self {
            csv,
            record: csv::ByteRecord::new(),
            decoder,
            delimiter: delimiter as char,
            warnings,
            width_hint,
        }
    }

    /// The width most rows in the first part of the file have, so a
    /// table can be laid out before every row has been read.
    pub fn width_hint(&self) -> usize {
        self.width_hint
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
        let row = self
            .record
            .iter()
            .map(|field| match self.decoder {
                Decoder::Utf8 | Decoder::Utf8Lossy => String::from_utf8_lossy(field).into_owned(),
                Decoder::Windows1252 => field.iter().map(|&b| windows_1252(b)).collect(),
            })
            .collect();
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

fn read_up_to(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = r.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// One pass over every byte, in chunks: counts the sequences that are
/// not UTF-8 and notes whether any real multibyte character appeared. A
/// character cut by a chunk boundary is carried into the next chunk;
/// one cut by the end of the file counts as invalid.
fn scan_utf8(r: &mut impl Read) -> std::io::Result<Utf8Scan> {
    let mut buf = vec![0u8; SAMPLE_BYTES];
    let mut carry: Vec<u8> = Vec::new();
    let mut scan = Utf8Scan::default();
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            if !carry.is_empty() {
                scan.invalid += 1;
            }
            return Ok(scan);
        }
        carry.extend_from_slice(&buf[..n]);
        loop {
            match std::str::from_utf8(&carry) {
                Ok(text) => {
                    scan.multibyte |= !text.is_ascii();
                    carry.clear();
                    break;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    scan.multibyte |= !carry[..valid].is_ascii();
                    match e.error_len() {
                        Some(bad) => {
                            scan.invalid += 1;
                            carry.drain(..valid + bad);
                        }
                        None => {
                            carry.drain(..valid);
                            break;
                        }
                    }
                }
            }
        }
    }
}

/// The width most rows of the sample have, the wider of two equally
/// common widths. The sample's last row may be cut off, so it counts
/// only when the sample holds the whole file.
fn width_of_sample(sample: &[u8], delimiter: u8, complete: bool) -> usize {
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .flexible(true)
        .from_reader(sample);
    let mut widths: Vec<usize> = reader
        .byte_records()
        .map_while(Result::ok)
        .map(|r| r.len())
        .collect();
    if !complete && widths.len() > 1 {
        widths.pop();
    }
    let mut counts: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
    for w in widths {
        *counts.entry(w).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by_key(|(width, count)| (*count, *width))
        .map(|(width, _)| width)
        .unwrap_or(0)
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
    fn a_utf8_file_with_a_stray_byte_stays_utf8() {
        // The third reviewer's export: 5,000 rows of "José,Zürich" in
        // UTF-8 and one stray byte on the last line. The strays are
        // replaced and said; the names are not turned into mojibake.
        let mut text: Vec<u8> = b"name,city\n".to_vec();
        for _ in 0..5_000 {
            text.extend_from_slice("José,Zürich\n".as_bytes());
        }
        text.extend_from_slice(b"last,\xE9\n");
        let d = parse(&text).unwrap();
        assert_eq!(d.rows[1], vec!["José", "Zürich"]);
        assert_eq!(d.rows[5_001], vec!["last", "\u{FFFD}"]);
        assert_eq!(d.warnings.as_slice(), &[REPLACED]);
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("stray.csv");
        std::fs::write(&path, &text).unwrap();
        let reader = Reader::open(&path).unwrap();
        assert_eq!(reader.warnings.as_slice(), &[REPLACED]);
        // Two strays in one chunk are both counted, and a run of them
        // does not become a loop.
        let scan = scan_utf8(&mut &b"a\xE9b\xE9c\xC3"[..]).unwrap();
        assert_eq!((scan.invalid, scan.multibyte), (3, false));
        let scan = scan_utf8(&mut "é".as_bytes()).unwrap();
        assert_eq!((scan.invalid, scan.multibyte), (0, true));
    }

    #[test]
    fn encodings_are_settled_over_the_whole_file() {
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

        // The reviewer's export: ASCII for the whole sample, a
        // Windows-1252 byte far past it. The file is Windows-1252.
        let dir = tempfile::TempDir::new().unwrap();
        let mut late: Vec<u8> = b"name,city\n".to_vec();
        for _ in 0..20_000 {
            late.extend_from_slice(b"fine,row\n");
        }
        late.extend_from_slice(b"M\xFCller,M\xFCnchen\n");
        let path = dir.path().join("late.csv");
        std::fs::write(&path, &late).unwrap();
        let mut reader = Reader::open(&path).unwrap();
        assert_eq!(reader.warnings.as_slice(), &[NOT_UTF8]);
        let mut last = None;
        while let Some(row) = reader.next_row().unwrap() {
            last = Some(row);
        }
        assert_eq!(last.unwrap(), vec!["Müller", "München"]);
        let d = parse(&late).unwrap();
        assert_eq!(d.rows[20_001], vec!["Müller", "München"]);

        // A multibyte character split by the validation chunk boundary
        // is still UTF-8; one cut off by the end of the file is not.
        let mut split = vec![b'a'; SAMPLE_BYTES - 1];
        split.extend_from_slice("é\n".as_bytes());
        let path = dir.path().join("split.csv");
        std::fs::write(&path, &split).unwrap();
        assert!(Reader::open(&path).unwrap().warnings.as_slice().is_empty());
        let path = dir.path().join("cut.csv");
        std::fs::write(&path, b"a,b\n\xC3").unwrap();
        assert_eq!(
            Reader::open(&path).unwrap().warnings.as_slice(),
            &[NOT_UTF8]
        );
    }

    #[test]
    fn the_width_is_the_one_most_sampled_rows_have() {
        // A title line above the real header (second review), one
        // ragged row and a wide totals row at the end of a small file
        // (third review): the usual width wins, and the last row of a
        // sample that holds the whole file counts like any other.
        let reader =
            Reader::from_bytes(b"Quarterly report\nRegion,Q1,Q2,Q3\nEast,1,2,3\n").unwrap();
        assert_eq!(reader.width_hint(), 4);
        let reader = Reader::from_bytes(b"a,b,c\n1,2,3,\n4,5,6\n7,8,9\n").unwrap();
        assert_eq!(reader.width_hint(), 3);
        let reader =
            Reader::from_bytes(b"Region,Amount\nEast,10\nWest,20\nTotal,30,notes,extra\n").unwrap();
        assert_eq!(reader.width_hint(), 2);
        let reader = Reader::from_bytes(b"a,b\n1,2,3\n").unwrap();
        assert_eq!(reader.width_hint(), 3, "a tie goes to the wider");
        // A sample that does not hold the whole file may end mid-row,
        // so its last row does not count.
        let mut long = b"a,b,c\n".to_vec();
        for _ in 0..8000 {
            long.extend_from_slice(b"1,2,3\n");
        }
        long.extend_from_slice(b"x,y,z,w,v,u,t,s,r,q,p,o,n,m,l,k,j,i,h,g,f\n");
        let reader = Reader::from_bytes(&long).unwrap();
        assert_eq!(reader.width_hint(), 3);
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
