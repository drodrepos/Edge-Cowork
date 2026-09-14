//! Delimited text: CSV and its relatives, with the delimiter found from
//! the file rather than assumed from its name. Rows stream one at a
//! time, so a large export costs the reader one row of memory, not the
//! whole file. The encoding is settled first by one pass over every
//! byte that weighs the evidence on both sides: a sample cannot tell
//! UTF-8 from a file that turns Windows-1252 on row nine hundred, one
//! stray byte must not turn a UTF-8 file into Windows-1252, and one
//! accidental byte pair that happens to be UTF-8 must not turn a
//! Windows-1252 file into UTF-8. The reading that explains more of the
//! file's non-ASCII bytes wins.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use super::{OfficeError, Warnings};

/// The largest delimited file this module reads.
pub const MAX_CSV_BYTES: u64 = 64 * 1024 * 1024;
/// How much of the file decides the delimiter, and the chunk the
/// encoding pass reads at a time.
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
    /// UTF-8 with stray bytes, each replaced by U+FFFD.
    Utf8Lossy,
    Windows1252,
}

/// What one pass over the file's bytes found: how many non-ASCII bytes
/// each reading explains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Utf8Scan {
    /// Bytes in sequences that are not UTF-8.
    invalid_bytes: usize,
    /// Bytes in valid multibyte UTF-8 characters.
    utf8_bytes: usize,
}

impl Utf8Scan {
    /// The reading that explains more of the non-ASCII bytes wins. No
    /// bad bytes is UTF-8. An accented character is two or three bytes
    /// of evidence for UTF-8; a stray is one byte against it. A UTF-8
    /// file with strays has far more of the first; a Windows-1252 file
    /// has an accent (one bad byte) in every name and an accidental
    /// UTF-8 character only now and then. A tie is read as UTF-8.
    fn decoder(self) -> Decoder {
        if self.invalid_bytes == 0 {
            Decoder::Utf8
        } else if self.utf8_bytes >= self.invalid_bytes {
            Decoder::Utf8Lossy
        } else {
            Decoder::Windows1252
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
        let stream: Box<dyn Read + Send> = Box::new(Cursor::new(sample.clone()).chain(file));
        Ok(Self::build(sample, stream, decoder))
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
        Ok(Self::build(sample, Box::new(Cursor::new(bytes)), decoder))
    }

    fn build(sample: Vec<u8>, stream: Box<dyn Read + Send>, decoder: Decoder) -> Self {
        let mut warnings = Warnings::default();
        match decoder {
            Decoder::Utf8 => {}
            Decoder::Utf8Lossy => warnings.note(REPLACED),
            Decoder::Windows1252 => warnings.note(NOT_UTF8),
        }
        let delimiter = detect_delimiter(&String::from_utf8_lossy(&sample));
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
        }
    }

    /// Pass over the next row without decoding it: `true` when there
    /// was one. For counting what is left.
    pub fn skip_row(&mut self) -> Result<bool, OfficeError> {
        self.csv
            .read_byte_record(&mut self.record)
            .map_err(|e| OfficeError::Unreadable(format!("malformed rows ({e})")))
    }

    /// The next row, or `None` at the end of the file.
    pub fn next_row(&mut self) -> Result<Option<Vec<String>>, OfficeError> {
        if !self.skip_row()? {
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

/// One pass over every byte, in chunks: counts the bytes in sequences
/// that are not UTF-8 and the bytes in real multibyte characters. A
/// character cut by a chunk boundary is carried into the next chunk;
/// one cut by the end of the file counts as invalid. A cursor moves
/// through each chunk, so a chunk full of bad bytes costs one pass.
fn scan_utf8(r: &mut impl Read) -> std::io::Result<Utf8Scan> {
    let mut buf = vec![0u8; SAMPLE_BYTES];
    let mut carry: Vec<u8> = Vec::new();
    let mut scan = Utf8Scan::default();
    let count = |scan: &mut Utf8Scan, valid: &[u8]| {
        if !valid.is_ascii() {
            scan.utf8_bytes += valid.iter().filter(|b| !b.is_ascii()).count();
        }
    };
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            scan.invalid_bytes += carry.len();
            return Ok(scan);
        }
        carry.extend_from_slice(&buf[..n]);
        let mut pos = 0;
        loop {
            match std::str::from_utf8(&carry[pos..]) {
                Ok(text) => {
                    count(&mut scan, text.as_bytes());
                    pos = carry.len();
                    break;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    count(&mut scan, &carry[pos..pos + valid]);
                    match e.error_len() {
                        Some(bad) => {
                            scan.invalid_bytes += bad;
                            pos += valid + bad;
                        }
                        None => {
                            pos += valid;
                            break;
                        }
                    }
                }
            }
        }
        carry.drain(..pos);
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
    fn the_encoding_is_decided_by_the_majority_of_the_evidence() {
        // The third reviewer's export: 5,000 rows of "José,Zürich" in
        // UTF-8 and one stray byte on the last line. The stray is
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
        assert_eq!(
            Reader::open(&path).unwrap().warnings.as_slice(),
            &[REPLACED]
        );

        // The fourth reviewer's export: a French Windows-1252 file where
        // an accented letter, a non-breaking space, and a closing
        // guillemet happen to form one valid UTF-8 character. The
        // accents outnumber the accident, so the file is Windows-1252.
        let french: Vec<u8> =
            b"Soci\xE9t\xE9 G\xE9n\xE9rale;1\xA0234,56;\xAB\xA0caf\xE9\xA0\xBB\n".to_vec();
        let scan = scan_utf8(&mut &french[..]).unwrap();
        assert_eq!((scan.invalid_bytes, scan.utf8_bytes), (7, 3));
        let d = parse(&french).unwrap();
        assert_eq!(d.rows[0][0], "Société Générale");
        assert_eq!(d.rows[0][2], "«\u{A0}café\u{A0}»");
        assert_eq!(d.warnings.as_slice(), &[NOT_UTF8]);

        // The fifth reviewer's export: six accented names in UTF-8 and
        // seven rows carrying a stray byte. Counted one for one the
        // strays won; counted by bytes the accents do, as they should.
        let mut mixed: Vec<u8> = b"name,city\n".to_vec();
        for name in ["José,Zürich\n", "René,Genève\n", "Noël,Liège\n"] {
            mixed.extend_from_slice(name.as_bytes());
        }
        for _ in 0..7 {
            mixed.extend_from_slice(b"legacy\xE9,x\n");
        }
        let scan = scan_utf8(&mut &mixed[..]).unwrap();
        assert_eq!((scan.invalid_bytes, scan.utf8_bytes), (7, 12));
        let d = parse(&mixed).unwrap();
        assert_eq!(d.rows[1], vec!["José", "Zürich"]);
        assert_eq!(d.rows[4], vec!["legacy\u{FFFD}", "x"]);
        assert_eq!(d.warnings.as_slice(), &[REPLACED]);

        // The counts themselves, and a run of bad bytes that is neither
        // a loop nor slow.
        let scan = scan_utf8(&mut &b"a\xE9b\xE9c\xC3"[..]).unwrap();
        assert_eq!((scan.invalid_bytes, scan.utf8_bytes), (3, 0));
        let scan = scan_utf8(&mut "é".as_bytes()).unwrap();
        assert_eq!((scan.invalid_bytes, scan.utf8_bytes), (0, 2));
        let junk = vec![0xE9u8; 4 * 1024 * 1024];
        let started = std::time::Instant::now();
        let scan = scan_utf8(&mut &junk[..]).unwrap();
        assert_eq!(scan.invalid_bytes, junk.len());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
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
