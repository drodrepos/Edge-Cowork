//! Pictures a new document takes from a working folder: PNG and JPEG,
//! known by their bytes, measured from their headers, and carried to the
//! document engine as base64 text.

/// The largest picture file taken, and all of a document's together.
pub const MAX_PICTURE_BYTES: u64 = 20 * 1024 * 1024;
pub const MAX_PICTURES_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Png,
    Jpeg,
}

impl Kind {
    /// The name the document engine's libraries use.
    pub fn short(self) -> &'static str {
        match self {
            Kind::Png => "png",
            Kind::Jpeg => "jpg",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measured {
    pub kind: Kind,
    pub width: u32,
    pub height: u32,
}

/// The picture's kind and pixel size, or why it cannot be placed.
pub fn measure(bytes: &[u8]) -> Result<Measured, String> {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    let found = if bytes.starts_with(PNG) {
        png_size(bytes).map(|(width, height)| Measured {
            kind: Kind::Png,
            width,
            height,
        })
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        jpeg_size(bytes).map(|(width, height)| Measured {
            kind: Kind::Jpeg,
            width,
            height,
        })
    } else {
        return Err("is not a PNG or JPEG picture; save or export it as one of those first".into());
    };
    match found {
        Some(m) if m.width > 0 && m.height > 0 => Ok(m),
        _ => Err("is damaged: its size cannot be read".into()),
    }
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let ihdr = bytes.get(8..24)?;
    (&ihdr[4..8] == b"IHDR").then(|| (be32(&ihdr[8..12]), be32(&ihdr[12..16])))
}

/// The size in the first start-of-frame segment, found by stepping from
/// segment to segment.
fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    loop {
        while *bytes.get(i)? != 0xFF {
            i += 1;
        }
        while *bytes.get(i)? == 0xFF {
            i += 1;
        }
        let marker = *bytes.get(i)?;
        i += 1;
        match marker {
            0xD8 | 0x01 | 0xD0..=0xD7 => continue,
            0xD9 | 0xDA => return None,
            _ => {}
        }
        let len = u16::from_be_bytes([*bytes.get(i)?, *bytes.get(i + 1)?]) as usize;
        if len < 2 {
            return None;
        }
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let seg = bytes.get(i + 2..i + 7)?;
            let height = u16::from_be_bytes([seg[1], seg[2]]) as u32;
            let width = u16::from_be_bytes([seg[3], seg[4]]) as u32;
            return Some((width, height));
        }
        i += len;
    }
}

/// Width and height in pixels at 96 per inch, shrunk to fit within the
/// box and never enlarged.
pub fn fit(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let scale = (f64::from(max_width) / f64::from(width))
        .min(f64::from(max_height) / f64::from(height))
        .min(1.0);
    (
        ((f64::from(width) * scale).round() as u32).max(1),
        ((f64::from(height) * scale).round() as u32).max(1),
    )
}

pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for k in 0..4 {
            if k <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * k)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard_vectors() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
        assert_eq!(base64(&[0xFF, 0xFE, 0xFD]), "//79");
    }

    #[test]
    fn png_and_jpeg_are_known_by_their_bytes_and_measured() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend(640u32.to_be_bytes());
        png.extend(480u32.to_be_bytes());
        png.extend([8, 6, 0, 0, 0]);
        assert_eq!(
            measure(&png),
            Ok(Measured {
                kind: Kind::Png,
                width: 640,
                height: 480
            })
        );

        // A JPEG with an APP0 segment before its frame header.
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpeg.extend([0u8; 14]);
        jpeg.extend([0xFF, 0xC0, 0x00, 0x11, 0x08, 0x01, 0x2C, 0x01, 0x90, 0x03]);
        jpeg.extend([0u8; 9]);
        assert_eq!(
            measure(&jpeg),
            Ok(Measured {
                kind: Kind::Jpeg,
                width: 400,
                height: 300
            })
        );

        assert!(
            measure(b"GIF89a....")
                .unwrap_err()
                .starts_with("is not a PNG or JPEG")
        );
        assert_eq!(
            measure(&[0xFF, 0xD8, 0xFF, 0xDA]).unwrap_err(),
            "is damaged: its size cannot be read"
        );
        assert_eq!(
            measure(&png[..20]).unwrap_err(),
            "is damaged: its size cannot be read"
        );
    }

    #[test]
    fn a_picture_shrinks_to_fit_and_is_never_enlarged() {
        assert_eq!(fit(1248, 400, 624, 864), (624, 200));
        assert_eq!(fit(300, 2000, 624, 864), (130, 864));
        assert_eq!(fit(100, 50, 624, 864), (100, 50));
    }
}
