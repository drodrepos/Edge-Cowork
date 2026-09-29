//! The palettes a deck is drawn in: colors for the dark opening, section,
//! and closing slides and the light slides between them, the accent the
//! layouts' one motif and big figures take, chart colors, and a pair of
//! fonts every Mac, Windows PC, and Google Slides has.

use serde_json::{Value, json};

pub(super) struct Palette {
    pub(super) name: &'static str,
    /// A few words on the palette's look, for the tool's description.
    pub(super) look: &'static str,
    /// The opening, section, and closing slides' background.
    dark: &'static str,
    /// The other slides' background.
    light: &'static str,
    /// Text on `light`.
    ink: &'static str,
    /// Text on `dark`.
    paper: &'static str,
    /// The motif, column headings, and big figures on `light`.
    accent: &'static str,
    /// The motif on `dark`.
    accent_on_dark: &'static str,
    /// Captions and slide numbers on `light`.
    muted: &'static str,
    /// Subtitles on `dark`.
    muted_on_dark: &'static str,
    /// Every other table row.
    band: &'static str,
    chart: [&'static str; 8],
    heading_font: &'static str,
    body_font: &'static str,
}

pub(super) const DEFAULT: &str = "harbor";

pub(super) const PALETTES: [Palette; 8] = [
    Palette {
        name: "harbor",
        look: "navy and blue, formal",
        dark: "14213D",
        light: "FFFFFF",
        ink: "1B2430",
        paper: "FFFFFF",
        accent: "1F6FB2",
        accent_on_dark: "7FB3E6",
        muted: "5B6573",
        muted_on_dark: "B8C2D1",
        band: "EEF3F8",
        chart: [
            "1F6FB2", "BE8734", "2A9D8F", "7A8699", "C8553D", "6A4C93", "2F4B26", "8A5A44",
        ],
        heading_font: "Georgia",
        body_font: "Arial",
    },
    Palette {
        name: "forest",
        look: "deep green, calm",
        dark: "1E3A2F",
        light: "FAFAF6",
        ink: "1F2A24",
        paper: "FAFAF6",
        accent: "2D6A4F",
        accent_on_dark: "95D5B2",
        muted: "5A665F",
        muted_on_dark: "BFD3C6",
        band: "EDF3EE",
        chart: [
            "2D6A4F", "BC823B", "4C956C", "7D8B84", "B5483F", "3D5A80", "6A4C93", "8C6A1E",
        ],
        heading_font: "Trebuchet MS",
        body_font: "Arial",
    },
    Palette {
        name: "ember",
        look: "dark brown and orange, energetic",
        dark: "2B1E1A",
        light: "FFFBF7",
        ink: "2B1E1A",
        paper: "FFFBF7",
        accent: "B83A0B",
        accent_on_dark: "FDBA74",
        muted: "6B5B53",
        muted_on_dark: "D6C3B8",
        band: "F8EDE4",
        chart: [
            "B83A0B", "1D4E89", "C3811C", "5F7470", "8E3B46", "2E7D5B", "6A4C93", "4A4A4A",
        ],
        heading_font: "Georgia",
        body_font: "Arial",
    },
    Palette {
        name: "slate",
        look: "charcoal and teal, neutral",
        dark: "1F2933",
        light: "FFFFFF",
        ink: "1F2933",
        paper: "FFFFFF",
        accent: "0F766E",
        accent_on_dark: "5EEAD4",
        muted: "52606D",
        muted_on_dark: "B6C2CD",
        band: "F0F4F8",
        chart: [
            "0F766E", "3E4C59", "D0800A", "7B8794", "BE123C", "6A4C93", "2563A8", "7A5C2E",
        ],
        heading_font: "Arial",
        body_font: "Arial",
    },
    Palette {
        name: "plum",
        look: "aubergine and violet, creative",
        dark: "2E1A47",
        light: "FFFFFF",
        ink: "241B2F",
        paper: "FFFFFF",
        accent: "7B2CBF",
        accent_on_dark: "D0A8F5",
        muted: "5F5470",
        muted_on_dark: "CFC4DD",
        band: "F4EFFA",
        chart: [
            "7B2CBF", "B68C05", "2B8FA3", "8C7E9E", "C73E54", "2E7D5B", "3D5A80", "8A5A44",
        ],
        heading_font: "Georgia",
        body_font: "Arial",
    },
    Palette {
        name: "mono",
        look: "black and white with red, stark",
        dark: "111111",
        light: "FFFFFF",
        ink: "111111",
        paper: "FFFFFF",
        accent: "C1121F",
        accent_on_dark: "FF7B7B",
        muted: "555555",
        muted_on_dark: "BBBBBB",
        band: "F2F2F2",
        chart: [
            "C1121F", "333333", "7A7A7A", "A33B45", "5C5C5C", "000000", "8B0000", "E5383B",
        ],
        heading_font: "Arial",
        body_font: "Arial",
    },
    Palette {
        name: "sky",
        look: "light blue, open",
        dark: "0B3C5D",
        light: "F7FAFC",
        ink: "102A43",
        paper: "F7FAFC",
        accent: "1768AC",
        accent_on_dark: "9FD3F5",
        muted: "486581",
        muted_on_dark: "BCCCDC",
        band: "E6F0F8",
        chart: [
            "1768AC", "00897B", "B7861A", "7D8FA3", "D1492A", "6A4C93", "2E5A3A", "8A5A44",
        ],
        heading_font: "Trebuchet MS",
        body_font: "Arial",
    },
    Palette {
        name: "sand",
        look: "warm stone and rust, earthy",
        dark: "3D3027",
        light: "FBF8F3",
        ink: "2F261F",
        paper: "FBF8F3",
        accent: "9C4221",
        accent_on_dark: "F6C28B",
        muted: "6B5E52",
        muted_on_dark: "D9CBBE",
        band: "F3ECE2",
        chart: [
            "9C4221", "3F6E6A", "B7801F", "857461", "6B3A5B", "2F4B7C", "4A5D23", "5A3E85",
        ],
        heading_font: "Georgia",
        body_font: "Arial",
    },
];

pub(super) fn named(name: &str) -> Option<&'static Palette> {
    PALETTES.iter().find(|p| p.name.eq_ignore_ascii_case(name))
}

impl Palette {
    /// The palette as the engine takes it.
    pub(super) fn spec(&self) -> Value {
        json!({
            "dark": self.dark,
            "light": self.light,
            "ink": self.ink,
            "paper": self.paper,
            "accent": self.accent,
            "accent_on_dark": self.accent_on_dark,
            "muted": self.muted,
            "muted_on_dark": self.muted_on_dark,
            "band": self.band,
            "chart": self.chart,
            "heading_font": self.heading_font,
            "body_font": self.body_font,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(hex: &str) -> f64 {
        let channel = |i: usize| {
            let c = u8::from_str_radix(&hex[i..i + 2], 16).unwrap() as f64 / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(0) + 0.7152 * channel(2) + 0.0722 * channel(4)
    }

    fn contrast(a: &str, b: &str) -> f64 {
        let (x, y) = (luminance(a), luminance(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    /// Text meets the contrast ordinary text needs on the background it
    /// sits on, and chart colors the contrast a graphic needs.
    #[test]
    fn every_palette_is_readable() {
        for p in &PALETTES {
            for (what, fg, bg, least) in [
                ("ink on light", p.ink, p.light, 7.0),
                ("ink on band", p.ink, p.band, 7.0),
                ("paper on dark", p.paper, p.dark, 7.0),
                ("accent on light", p.accent, p.light, 4.5),
                ("accent on dark", p.accent_on_dark, p.dark, 4.5),
                ("muted on light", p.muted, p.light, 4.5),
                ("muted on dark", p.muted_on_dark, p.dark, 4.5),
            ] {
                let got = contrast(fg, bg);
                assert!(got >= least, "{}: {what} is {got:.2}", p.name);
            }
            for c in p.chart {
                let got = contrast(c, p.light);
                assert!(got >= 3.0, "{}: chart color {c} is {got:.2}", p.name);
            }
        }
    }

    /// Every chart color can be told from every other: a pie's slices and
    /// a chart's series each take one.
    #[test]
    fn chart_colors_are_distinct() {
        let apart = |a: &str, b: &str| {
            let channel = |h: &str, i: usize| i32::from_str_radix(&h[i..i + 2], 16).unwrap();
            let d: i32 = [0, 2, 4]
                .iter()
                .map(|i| (channel(a, *i) - channel(b, *i)).pow(2))
                .sum();
            (d as f64).sqrt()
        };
        for p in &PALETTES {
            for (i, a) in p.chart.iter().enumerate() {
                for b in &p.chart[i + 1..] {
                    assert!(apart(a, b) >= 40.0, "{}: {a} and {b} are too alike", p.name);
                }
            }
        }
    }

    #[test]
    fn names_are_distinct_and_the_default_is_one_of_them() {
        let mut names: Vec<&str> = PALETTES.iter().map(|p| p.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), PALETTES.len());
        assert!(named(DEFAULT).is_some());
    }
}
