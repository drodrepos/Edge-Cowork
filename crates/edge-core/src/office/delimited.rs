//! Delimited text: CSV and its relatives, with the delimiter found from
//! the file rather than assumed from its name. Rows stream one at a
//! time, so a large export costs the reader one row of memory, not the
//! whole file. The encoding is settled first by one pass over every
//! byte, and the rule is plain: a file that is valid UTF-8 is UTF-8;
//! anything else is read as Windows-1252, the encoding older
//! spreadsheet exports use, and the reply says so. A UTF-8 file with a
//! few stray bytes, a broken export, is read as Windows-1252 too;
//! weighing the evidence to tell the two apart failed on real files in
//! both directions (a French export with guillemet quoting, a UTF-8
//! export with more strays than accents), so the reader does not guess.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use super::{OfficeError, Warnings};

/// The largest delimited file this module reads.
pub const MAX_CSV_BYTES: u64 = 64 * 1024 * 1024;
/// How much of the file decides the delimiter, and the chunk the
/// encoding pass reads at a time.
const SAMPLE_BYTES: usize = 64 * 1024;

pub const NOT_UTF8: &str = "The file is not UTF-8 text; it was read as Windows-1252.";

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
        let decoder = if is_utf8(&mut file).map_err(unreadable)? {
            Decoder::Utf8
        } else {
            Decoder::Windows1252
        };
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
                let decoder = if is_utf8(&mut &body[..]).expect("reading from memory cannot fail") {
                    Decoder::Utf8
                } else {
                    Decoder::Windows1252
                };
                (decoder, body.to_vec())
            };
        let sample = bytes[..SAMPLE_BYTES.min(bytes.len())].to_vec();
        Ok(Self::build(sample, Box::new(Cursor::new(bytes)), decoder))
    }

    fn build(sample: Vec<u8>, stream: Box<dyn Read + Send>, decoder: Decoder) -> Self {
        let mut warnings = Warnings::default();
        if decoder == Decoder::Windows1252 {
            warnings.note(NOT_UTF8);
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

    /// How many fields the row just read or passed over had.
    pub fn last_width(&self) -> usize {
        self.record.len()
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
                Decoder::Utf8 => String::from_utf8_lossy(field).into_owned(),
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

/// Whether every byte is UTF-8, read in chunks. A character cut by a
/// chunk boundary is carried into the next chunk; one cut by the end of
/// the file is not UTF-8. A cursor moves through each chunk, so a chunk
/// full of bad bytes costs one pass.
fn is_utf8(r: &mut impl Read) -> std::io::Result<bool> {
    let mut buf = vec![0u8; SAMPLE_BYTES];
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok(carry.is_empty());
        }
        carry.extend_from_slice(&buf[..n]);
        match std::str::from_utf8(&carry) {
            Ok(_) => carry.clear(),
            Err(e) => {
                if e.error_len().is_some() {
                    return Ok(false);
                }
                let valid = e.valid_up_to();
                carry.drain(..valid);
            }
        }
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
    fn a_file_that_is_not_utf8_is_read_as_windows_1252_and_says_so() {
        // A French Windows-1252 export with guillemet quoting, where an
        // accented letter, a non-breaking space, and a closing guillemet
        // happen to form a valid UTF-8 character on every row: still
        // Windows-1252, whatever the accidents weigh.
        let french: Vec<u8> =
            b"terme;note\n\xAB\xA0march\xE9\xA0\xBB;retenu\n\xAB\xA0soci\xE9t\xE9\xA0\xBB;retenu\n\xAB\xA0r\xE9sum\xE9\xA0\xBB;refus\xE9\n".to_vec();
        let d = parse(&french).unwrap();
        assert_eq!(d.rows[1][0], "«\u{A0}marché\u{A0}»");
        assert_eq!(d.rows[2][0], "«\u{A0}société\u{A0}»");
        assert_eq!(d.rows[3][1], "refusé");
        assert_eq!(d.warnings.as_slice(), &[NOT_UTF8]);

        // The trade-off, pinned: a UTF-8 export with stray bytes is a
        // broken file, and it is read as Windows-1252 and said so, its
        // real accents included. No weighing of the two.
        let mut mixed: Vec<u8> = b"name,city\n".to_vec();
        for _ in 0..5_000 {
            mixed.extend_from_slice("José,Zürich\n".as_bytes());
        }
        mixed.extend_from_slice(b"last,\xE9\n");
        let d = parse(&mixed).unwrap();
        assert_eq!(d.rows[1], vec!["JosÃ©", "ZÃ¼rich"]);
        assert_eq!(d.rows[5_001], vec!["last", "é"]);
        assert_eq!(d.warnings.as_slice(), &[NOT_UTF8]);
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("mixed.csv");
        std::fs::write(&path, &mixed).unwrap();
        assert_eq!(
            Reader::open(&path).unwrap().warnings.as_slice(),
            &[NOT_UTF8]
        );

        // A run of bad bytes is neither a loop nor slow.
        let junk = vec![0xE9u8; 4 * 1024 * 1024];
        let started = std::time::Instant::now();
        assert!(!is_utf8(&mut &junk[..]).unwrap());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert!(is_utf8(&mut "é".as_bytes()).unwrap());
        assert!(!is_utf8(&mut &b"a\xC3"[..]).unwrap());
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
