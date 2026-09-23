//! The header at the top of a skill file: lines between two `---` lines,
//! each `key: value`. Only what skill headers use is read — plain,
//! single-quoted, and double-quoted values, `|` and `>` blocks, and one
//! level of nesting (`metadata:` with its entries indented beneath).
//! Keys the app does not use are passed over.

/// The parts of a header the app uses.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Header {
    pub name: Option<String>,
    pub description: Option<String>,
    /// The entries under `metadata:`, in order.
    pub metadata: Vec<(String, String)>,
}

impl Header {
    /// The keywords in a skill file's header, if the header reads.
    pub fn parse_keywords(text: &str) -> Option<Vec<String>> {
        split(text).ok().map(|(header, _)| header.keywords())
    }

    /// `metadata.keywords`, split at commas.
    pub fn keywords(&self) -> Vec<String> {
        self.metadata
            .iter()
            .rev()
            .find(|(k, _)| k == "keywords")
            .map(|(_, v)| {
                v.split(',')
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Split a skill file into its header and the text after it.
pub fn split(text: &str) -> Result<(Header, &str), String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let missing = || {
        "The file doesn't start with a header: a line of three hyphens, the name and \
         description, and another line of three hyphens."
            .to_string()
    };
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().ok_or_else(missing)?;
    if first.trim_end() != "---" {
        return Err(missing());
    }
    let mut header_lines = Vec::new();
    let mut consumed = first.len();
    let mut closed = false;
    for line in lines {
        consumed += line.len();
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        header_lines.push(line.trim_end_matches(['\n', '\r']));
    }
    if !closed {
        return Err("The header has no closing line of three hyphens.".into());
    }
    Ok((parse(&header_lines)?, &text[consumed..]))
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn is_blank_or_comment(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.starts_with('#')
}

fn parse(lines: &[&str]) -> Result<Header, String> {
    let mut header = Header::default();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if is_blank_or_comment(line) {
            continue;
        }
        if line.starts_with('\t') {
            return Err(format!(
                "Header line {i} is indented with a tab; use spaces."
            ));
        }
        if indent(line) > 0 {
            // Belongs to a key passed over above.
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            return Err(format!("Header line {i} isn't a `key: value` line."));
        };
        let key = key.trim();
        let rest = rest.trim();
        // The lines beneath this key: indented, or list items, which YAML
        // writers commonly put at the key's own indent.
        let start = i;
        while i < lines.len()
            && (lines[i].trim().is_empty() || indent(lines[i]) > 0 || lines[i].starts_with("- "))
        {
            i += 1;
        }
        let nested = &lines[start..i];
        match key {
            "name" | "description" => {
                let value = scalar(rest, nested).map_err(|e| format!("The {key}: {e}"))?;
                if key == "name" {
                    header.name = Some(value);
                } else {
                    header.description = Some(value);
                }
            }
            "metadata" if rest.is_empty() => {
                // Entries sit at the shallowest indent; anything deeper
                // continues the entry above it.
                let depth = nested
                    .iter()
                    .filter(|l| !is_blank_or_comment(l))
                    .map(|l| indent(l))
                    .min()
                    .unwrap_or(0);
                for (n, entry) in nested.iter().enumerate() {
                    if is_blank_or_comment(entry) {
                        continue;
                    }
                    // A list item belongs to the entry above it, read as a
                    // comma-separated value (how keywords are split).
                    if let Some(item) = entry.trim_start().strip_prefix("- ") {
                        if let Some((_, value)) = header.metadata.last_mut() {
                            if !value.is_empty() {
                                value.push_str(", ");
                            }
                            value.push_str(&scalar(item.trim(), &[]).unwrap_or_default());
                        }
                        continue;
                    }
                    if indent(entry) > depth {
                        if let Some((_, value)) = header.metadata.last_mut() {
                            value.push(' ');
                            value.push_str(strip_comment(entry.trim()));
                        }
                        continue;
                    }
                    let Some((k, v)) = entry.trim().split_once(':') else {
                        return Err(format!(
                            "Header line {} under metadata isn't a `key: value` line.",
                            start + n + 1
                        ));
                    };
                    let v = scalar(v.trim(), &[])
                        .map_err(|e| format!("The metadata's {}: {e}", k.trim()))?;
                    header.metadata.push((k.trim().to_string(), v));
                }
            }
            _ => {}
        }
    }
    Ok(header)
}

/// One value: inline after the colon, or a `|`/`>` block beneath it, or a
/// plain value continued on indented lines.
fn scalar(rest: &str, continued: &[&str]) -> Result<String, String> {
    if let Some(style) = rest.chars().next().filter(|c| *c == '|' || *c == '>') {
        let indicators = &rest[1..];
        if !indicators
            .chars()
            .all(|c| matches!(c, '-' | '+' | '1'..='9'))
        {
            return Err("its block marker isn't one this app reads.".into());
        }
        return Ok(block(style, continued));
    }
    if let Some(inner) = rest.strip_prefix('"') {
        return double_quoted(inner);
    }
    if let Some(inner) = rest.strip_prefix('\'') {
        let Some(end) = find_single_close(inner) else {
            return Err("its quoted text isn't closed on the same line.".into());
        };
        return Ok(inner[..end].replace("''", "'"));
    }
    let mut value = strip_comment(rest).to_string();
    for line in continued {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if !value.is_empty() {
            value.push(' ');
        }
        value.push_str(strip_comment(t));
    }
    Ok(value)
}

fn strip_comment(text: &str) -> &str {
    match text.find(" #") {
        Some(at) => text[..at].trim_end(),
        None => text,
    }
}

fn find_single_close(inner: &str) -> Option<usize> {
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return Some(i);
        }
        i += 1;
    }
    None
}

fn double_quoted(inner: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Ok(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some(other) => {
                    return Err(format!(
                        "its quoted text has an escape this app doesn't read: \\{other}."
                    ));
                }
                None => break,
            },
            c => out.push(c),
        }
    }
    Err("its quoted text isn't closed on the same line.".into())
}

/// A `|` block keeps its line breaks; a `>` block joins lines with spaces
/// and keeps blank lines as breaks. Either is dedented by its first line.
fn block(style: char, lines: &[&str]) -> String {
    let depth = lines
        .iter()
        .find(|l| !l.trim().is_empty())
        .map(|l| indent(l))
        .unwrap_or(0);
    // At most `depth` leading spaces come off each line; a line indented
    // less loses only the spaces it has.
    let dedented: Vec<&str> = lines
        .iter()
        .map(|l| {
            let spaces = indent(l).min(depth);
            &l[spaces..]
        })
        .collect();
    let text = if style == '|' {
        dedented.join("\n")
    } else {
        let mut out = String::new();
        for line in dedented {
            if line.trim().is_empty() {
                out.push('\n');
            } else {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push(' ');
                }
                out.push_str(line.trim_end());
            }
        }
        out
    };
    text.trim().to_string()
}

/// `text` as a double-quoted header value that [`split`] reads back.
pub fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
