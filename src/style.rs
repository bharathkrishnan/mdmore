use std::io::{self, Write};

use crossterm::style::{Attribute, Color, ContentStyle};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub foreground: Option<Color>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub dim: bool,
    pub strike: bool,
}

impl Style {
    pub const fn color(color: Color) -> Self {
        Self {
            foreground: Some(color),
            bold: false,
            italic: false,
            underline: false,
            dim: false,
            strike: false,
        }
    }

    pub fn content(self, highlight: bool) -> ContentStyle {
        let mut style = ContentStyle {
            foreground_color: self.foreground,
            ..ContentStyle::default()
        };
        for (enabled, attribute) in [
            (self.bold, Attribute::Bold),
            (self.italic, Attribute::Italic),
            (self.underline, Attribute::Underlined),
            (self.dim, Attribute::Dim),
            (self.strike, Attribute::CrossedOut),
        ] {
            if enabled {
                style.attributes.set(attribute);
            }
        }
        if highlight {
            style.background_color = Some(Color::DarkYellow);
            style.foreground_color = Some(Color::Black);
            style.attributes.set(Attribute::Bold);
        }
        style
    }
}

const ATTR_BOLD: u8 = 1 << 0;
const ATTR_ITALIC: u8 = 1 << 1;
const ATTR_UNDERLINE: u8 = 1 << 2;
const ATTR_DIM: u8 = 1 << 3;
const ATTR_STRIKE: u8 = 1 << 4;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct ActiveStyle {
    foreground: Option<Color>,
    highlight_bg: bool,
    attrs: u8,
}

impl ActiveStyle {
    #[inline]
    fn from_style(style: Style, highlight: bool) -> Self {
        let mut attrs = 0u8;
        if style.bold || highlight {
            attrs |= ATTR_BOLD;
        }
        if style.italic {
            attrs |= ATTR_ITALIC;
        }
        if style.underline {
            attrs |= ATTR_UNDERLINE;
        }
        if style.dim {
            attrs |= ATTR_DIM;
        }
        if style.strike {
            attrs |= ATTR_STRIKE;
        }
        if highlight {
            Self {
                foreground: Some(Color::Black),
                highlight_bg: true,
                attrs,
            }
        } else {
            Self {
                foreground: style.foreground,
                highlight_bg: false,
                attrs,
            }
        }
    }

    #[inline]
    fn is_default(self) -> bool {
        self.foreground.is_none() && !self.highlight_bg && self.attrs == 0
    }
}

#[inline]
fn push_bytes(buf: &mut [u8], len: &mut usize, bytes: &[u8]) {
    let end = *len + bytes.len();
    buf[*len..end].copy_from_slice(bytes);
    *len = end;
}

#[inline]
fn push_u8_dec(buf: &mut [u8], len: &mut usize, n: u8) {
    if n >= 100 {
        buf[*len] = b'0' + n / 100;
        buf[*len + 1] = b'0' + (n / 10) % 10;
        buf[*len + 2] = b'0' + n % 10;
        *len += 3;
    } else if n >= 10 {
        buf[*len] = b'0' + n / 10;
        buf[*len + 1] = b'0' + n % 10;
        *len += 2;
    } else {
        buf[*len] = b'0' + n;
        *len += 1;
    }
}

#[inline]
fn fg_fixed(color: Color) -> Option<&'static [u8]> {
    Some(match color {
        Color::Reset => b"\x1b[39m",
        Color::Black => b"\x1b[38;5;0m",
        Color::DarkRed => b"\x1b[38;5;1m",
        Color::DarkGreen => b"\x1b[38;5;2m",
        Color::DarkYellow => b"\x1b[38;5;3m",
        Color::DarkBlue => b"\x1b[38;5;4m",
        Color::DarkMagenta => b"\x1b[38;5;5m",
        Color::DarkCyan => b"\x1b[38;5;6m",
        Color::Grey => b"\x1b[38;5;7m",
        Color::DarkGrey => b"\x1b[38;5;8m",
        Color::Red => b"\x1b[38;5;9m",
        Color::Green => b"\x1b[38;5;10m",
        Color::Yellow => b"\x1b[38;5;11m",
        Color::Blue => b"\x1b[38;5;12m",
        Color::Magenta => b"\x1b[38;5;13m",
        Color::Cyan => b"\x1b[38;5;14m",
        Color::White => b"\x1b[38;5;15m",
        Color::Rgb { .. } | Color::AnsiValue(_) => return None,
    })
}

#[inline]
fn push_fg_color(buf: &mut [u8], len: &mut usize, color: Color) {
    if let Some(fixed) = fg_fixed(color) {
        push_bytes(buf, len, fixed);
        return;
    }
    match color {
        Color::Rgb { r, g, b } => {
            push_bytes(buf, len, b"\x1b[38;2;");
            push_u8_dec(buf, len, r);
            push_bytes(buf, len, b";");
            push_u8_dec(buf, len, g);
            push_bytes(buf, len, b";");
            push_u8_dec(buf, len, b);
            push_bytes(buf, len, b"m");
        }
        Color::AnsiValue(val) => {
            push_bytes(buf, len, b"\x1b[38;5;");
            push_u8_dec(buf, len, val);
            push_bytes(buf, len, b"m");
        }
        _ => unreachable!(),
    }
}

struct StyledWriter<'a, W> {
    out: &'a mut W,
    active: ActiveStyle,
}

impl<W: Write> StyledWriter<'_, W> {
    #[inline]
    fn piece(&mut self, text: &str, style: ActiveStyle) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if self.active == style {
            return self.out.write_all(text.as_bytes());
        }
        let mut seq = [0u8; 64];
        let mut len = 0usize;
        if self.active.attrs != style.attrs {
            // Disabling attributes individually is subtle (bold and dim share
            // a reset). Reset once, then establish the complete new style.
            if !self.active.is_default() {
                push_bytes(&mut seq, &mut len, b"\x1b[0m");
            }
            if style.highlight_bg {
                push_bytes(&mut seq, &mut len, b"\x1b[48;5;3m");
            }
            if let Some(color) = style.foreground {
                push_fg_color(&mut seq, &mut len, color);
            }
            if style.attrs & ATTR_BOLD != 0 {
                push_bytes(&mut seq, &mut len, b"\x1b[1m");
            }
            if style.attrs & ATTR_ITALIC != 0 {
                push_bytes(&mut seq, &mut len, b"\x1b[3m");
            }
            if style.attrs & ATTR_UNDERLINE != 0 {
                push_bytes(&mut seq, &mut len, b"\x1b[4m");
            }
            if style.attrs & ATTR_DIM != 0 {
                push_bytes(&mut seq, &mut len, b"\x1b[2m");
            }
            if style.attrs & ATTR_STRIKE != 0 {
                push_bytes(&mut seq, &mut len, b"\x1b[9m");
            }
        } else {
            if self.active.foreground != style.foreground {
                push_fg_color(&mut seq, &mut len, style.foreground.unwrap_or(Color::Reset));
            }
            if self.active.highlight_bg != style.highlight_bg {
                if style.highlight_bg {
                    push_bytes(&mut seq, &mut len, b"\x1b[48;5;3m");
                } else {
                    push_bytes(&mut seq, &mut len, b"\x1b[49m");
                }
            }
        }
        if len > 0 {
            self.out.write_all(&seq[..len])?;
        }
        self.active = style;
        self.out.write_all(text.as_bytes())
    }

    #[inline]
    fn finish(self) -> io::Result<()> {
        if !self.active.is_default() {
            self.out.write_all(b"\x1b[0m")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

#[derive(Clone, Debug, Default)]
pub struct Line {
    pub spans: Vec<Span>,
    pub width: usize,
    /// Approximate byte offset in the original Markdown, used for resize anchoring.
    pub source: usize,
}

impl Line {
    pub(crate) fn with_capacity(spans: usize, source: usize) -> Self {
        Self {
            spans: Vec::with_capacity(spans),
            width: 0,
            source,
        }
    }

    pub fn push(&mut self, text: &str, style: Style) {
        self.push_sized(text, style, UnicodeWidthStr::width(text));
    }

    pub(crate) fn push_sized(&mut self, text: &str, style: Style, width: usize) {
        self.width += width;
        if let Some(span) = self.spans.last_mut().filter(|span| span.style == style) {
            span.text.push_str(text);
        } else {
            self.spans.push(Span {
                text: text.to_owned(),
                style,
            });
        }
    }

    pub(crate) fn push_owned(&mut self, text: String, style: Style, width: usize) {
        self.width += width;
        if let Some(span) = self.spans.last_mut().filter(|span| span.style == style) {
            span.text.push_str(&text);
        } else {
            self.spans.push(Span { text, style });
        }
    }

    pub fn plain(&self) -> String {
        let len: usize = self.spans.iter().map(|span| span.text.len()).sum();
        let mut out = String::with_capacity(len);
        for span in &self.spans {
            out.push_str(&span.text);
        }
        out
    }

    /// Emit each span's style so any row can begin a page.
    pub fn write(&self, out: &mut impl Write, color: bool, query: &str) -> io::Result<()> {
        if !color {
            for span in &self.spans {
                out.write_all(span.text.as_bytes())?;
            }
            return Ok(());
        }
        let mut writer = StyledWriter {
            out,
            active: ActiveStyle::default(),
        };
        if query.is_empty() || !self.contains_query(query) {
            for span in &self.spans {
                if span.style == Style::default() && writer.active.is_default() {
                    writer.out.write_all(span.text.as_bytes())?;
                } else {
                    writer.piece(&span.text, ActiveStyle::from_style(span.style, false))?;
                }
            }
            return writer.finish();
        }
        let plain = self.plain();
        let matches: Vec<_> = plain
            .match_indices(query)
            .map(|(i, _)| i..i + query.len())
            .collect();
        let mut offset = 0;
        let mut next_match = 0;
        for span in &self.spans {
            let mut start = 0;
            let mut active = false;
            for (index, grapheme) in span.text.grapheme_indices(true) {
                while matches
                    .get(next_match)
                    .is_some_and(|range| range.end <= offset + index)
                {
                    next_match += 1;
                }
                let highlighted = matches
                    .get(next_match)
                    .is_some_and(|range| range.start < offset + index + grapheme.len());
                if highlighted != active {
                    if index > start {
                        writer.piece(
                            &span.text[start..index],
                            ActiveStyle::from_style(span.style, active),
                        )?;
                    }
                    start = index;
                    active = highlighted;
                }
            }
            writer.piece(
                &span.text[start..],
                ActiveStyle::from_style(span.style, active),
            )?;
            offset += span.text.len();
        }
        writer.finish()
    }

    /// Fast allocation-free check whether `query` appears anywhere in this line.
    fn contains_query(&self, query: &str) -> bool {
        let needle = query.as_bytes();
        if needle.is_empty() {
            return true;
        }
        if let [span] = self.spans.as_slice() {
            return memchr::memmem::find(span.text.as_bytes(), needle).is_some();
        }
        // Quick single-span hit before falling back to cross-span matching.
        let mut total = 0usize;
        for span in &self.spans {
            let bytes = span.text.as_bytes();
            total += bytes.len();
            if bytes.len() >= needle.len() && memchr::memmem::find(bytes, needle).is_some() {
                return true;
            }
        }
        if total < needle.len() {
            return false;
        }
        // Only check cross-span boundaries using needle's first byte.
        let first = needle[0];
        for (span_idx, span) in self.spans.iter().enumerate() {
            let bytes = span.text.as_bytes();
            let start_min = bytes.len().saturating_sub(needle.len() - 1);
            let mut pos = start_min;
            while let Some(rel) = memchr::memchr(first, &bytes[pos..]) {
                let abs = pos + rel;
                let tail = &bytes[abs..];
                if needle.starts_with(tail) {
                    let mut matched = tail.len();
                    for next_span in &self.spans[span_idx + 1..] {
                        let nb = next_span.text.as_bytes();
                        let need = needle.len() - matched;
                        let take = nb.len().min(need);
                        if nb[..take] != needle[matched..matched + take] {
                            break;
                        }
                        matched += take;
                        if matched == needle.len() {
                            return true;
                        }
                    }
                }
                pos = abs + 1;
            }
        }
        false
    }
}

/// Search styled spans without allocating a concatenated string for each row.
pub(crate) struct Search<'a> {
    query: &'a str,
    finder: memchr::memmem::Finder<'a>,
    fallback: Vec<usize>,
}

impl<'a> Search<'a> {
    pub(crate) fn new(query: &'a str) -> Self {
        let bytes = query.as_bytes();
        let mut fallback = vec![0; bytes.len()];
        let mut matched = 0;
        for index in 1..bytes.len() {
            while matched > 0 && bytes[index] != bytes[matched] {
                matched = fallback[matched - 1];
            }
            if bytes[index] == bytes[matched] {
                matched += 1;
            }
            fallback[index] = matched;
        }
        Self {
            query,
            finder: memchr::memmem::Finder::new(bytes),
            fallback,
        }
    }

    pub(crate) fn contains(&self, line: &Line) -> bool {
        if self.query.is_empty() {
            return true;
        }
        if let [span] = line.spans.as_slice() {
            return self.finder.find(span.text.as_bytes()).is_some();
        }
        let needle = self.query.as_bytes();
        let mut matched = 0;
        for span in &line.spans {
            let mut remaining = span.text.as_bytes();
            while !remaining.is_empty() {
                if matched == 0 {
                    let Some(index) = memchr::memchr(needle[0], remaining) else {
                        break;
                    };
                    remaining = &remaining[index..];
                }
                let byte = remaining[0];
                remaining = &remaining[1..];
                while matched > 0 && byte != needle[matched] {
                    matched = self.fallback[matched - 1];
                }
                if byte == needle[matched] {
                    matched += 1;
                    if matched == needle.len() {
                        return true;
                    }
                }
            }
        }
        false
    }
}

/// Remove control characters and bidi embedding/isolate markers. Keep emoji joiners.
pub fn safe_text(text: &str) -> String {
    text.chars().filter(|&c| !unsafe_char(c)).collect()
}

pub fn unsafe_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub fn truncate(text: &str, width: usize) -> String {
    let mut result = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let size = UnicodeWidthStr::width(grapheme);
        if used + size > width {
            break;
        }
        result.push_str(grapheme);
        used += size;
    }
    result
}
