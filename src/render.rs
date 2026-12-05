//! Render Markdown events as styled terminal rows.
use std::borrow::Cow;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use crossterm::style::Color;
use pulldown_cmark::{
    Alignment, CodeBlockKind, CowStr, Event, LinkType, OffsetIter, Options, Parser, Tag, TagEnd,
};
use syntect::highlighting::{FontStyle, HighlightIterator, HighlightState, Highlighter, Theme};
use syntect::parsing::{ParseState, ScopeStack, SyntaxSet};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::style::{Line, Style, safe_text, truncate, unsafe_char};

const ACCENT: Style = Style::color(Color::Cyan);
const MUTED: Style = Style::color(Color::DarkGrey);
const CODE: Style = Style::color(Color::Yellow);
/// Default foreground style of syntect's `base16-ocean.dark` theme for plain text.
const PLAIN_CODE: Style = Style::color(Color::Rgb {
    r: 192,
    g: 197,
    b: 206,
});
const HIGHLIGHT_LIMIT: usize = 16 * 1024;
const HIGHLIGHT_CACHE_SIZE: usize = 1024;
const HIGHLIGHT_CACHE_MAX_LINE: usize = 256;
const HEADING_PREFIXES: [&str; 7] = ["", "# ", "## ", "### ", "#### ", "##### ", "###### "];
const SPACES: &str = "                                                                ";
const DASHES: &str = "────────────────────────────────────────────────────────────────";

static SYNTAXES: OnceLock<SyntaxSet> = OnceLock::new();
static THEME: OnceLock<Theme> = OnceLock::new();
static HIGHLIGHTER: OnceLock<Highlighter<'static>> = OnceLock::new();

fn syntax_theme() -> &'static Theme {
    THEME.get_or_init(|| {
        syntect::dumps::from_uncompressed_data(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/base16-ocean.dark.bin"
        )))
        .expect("build-time syntax theme")
    })
}

#[inline]
fn highlighter() -> &'static Highlighter<'static> {
    HIGHLIGHTER.get_or_init(|| Highlighter::new(syntax_theme()))
}

// Scan long printable runs eight bytes at a time using portable integer
// operations. Short words stay on the scalar path; suspicious chunks are
// rescanned byte by byte so borrow propagation cannot affect the boundary.
#[inline]
fn printable_prefix(bytes: &[u8], minimum: u8) -> usize {
    let mut index = 0;
    for &byte in bytes.iter().take(8) {
        if byte < minimum || byte > b'~' {
            return index;
        }
        index += 1;
    }
    const HIGH: u64 = 0x8080_8080_8080_8080;
    const ONES: u64 = 0x0101_0101_0101_0101;
    let lower = u64::from(minimum) * ONES;
    while let Some(chunk) = bytes.get(index..index.saturating_add(8)) {
        let word = u64::from_ne_bytes(chunk.try_into().expect("eight-byte chunk"));
        let below = word.wrapping_sub(lower) & !word & HIGH;
        let del = word ^ (0x7f * ONES);
        let is_del = del.wrapping_sub(ONES) & !del & HIGH;
        if (word & HIGH) | below | is_del != 0 {
            break;
        }
        index += 8;
    }
    index
        + bytes[index..]
            .iter()
            .take_while(|&&byte| byte >= minimum && byte <= b'~')
            .count()
}

/// Display width of verified standalone non-ASCII scalar values that are never
/// whitespace, never unsafe, and never join with a following standalone or
/// plain-ASCII character under UAX #29. Returns 0 for everything else.
#[inline]
fn standalone_width(c: char) -> usize {
    match c {
        '\u{3001}'..='\u{3003}'
        | '\u{3008}'..='\u{3011}'
        | '\u{3014}'..='\u{301F}'
        | '\u{3041}'..='\u{3096}'
        | '\u{30A1}'..='\u{30FA}'
        | '\u{30FC}'..='\u{30FE}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{AC00}'..='\u{D7A3}'
        | '\u{FF01}'..='\u{FF5E}' => 2,
        '\u{00A1}'..='\u{00AC}'
        | '\u{00AE}'..='\u{00FF}'
        | '\u{0100}'..='\u{024F}'
        | '\u{0391}'..='\u{03A1}'
        | '\u{03A3}'..='\u{03CE}'
        | '\u{0400}'..='\u{0481}'
        | '\u{048A}'..='\u{04FF}'
        | '\u{05D0}'..='\u{05EA}'
        | '\u{0621}'..='\u{063A}'
        | '\u{0641}'..='\u{064A}' => 1,
        _ => 0,
    }
}

#[inline]
fn is_hangul_l(c: char) -> bool {
    ('\u{1100}'..='\u{1112}').contains(&c)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FastKind {
    AsciiSpace,
    AsciiWord,
    AsciiBreak,
    Wide,
    Narrow,
    HangulL,
    Other,
}

impl FastKind {
    #[inline]
    fn classify(c: char) -> Self {
        if c.is_ascii() {
            match c as u8 {
                b' ' => Self::AsciiSpace,
                b'!'..=b'~' => Self::AsciiWord,
                b'\n' | b'\r' | b'\t' => Self::AsciiBreak,
                _ => Self::Other,
            }
        } else {
            match standalone_width(c) {
                2 => Self::Wide,
                1 => Self::Narrow,
                _ if is_hangul_l(c) => Self::HangulL,
                _ => Self::Other,
            }
        }
    }

    #[inline]
    fn is_safe_boundary(self) -> bool {
        !matches!(self, Self::Other)
    }
}

/// Single-decode forward scanner over `rest` with 1-character lookahead.
struct FastChars<'a> {
    rest: &'a str,
    iter: std::str::CharIndices<'a>,
    cur: Option<(usize, char, FastKind)>,
}

impl<'a> FastChars<'a> {
    #[inline]
    fn new(rest: &'a str) -> Self {
        let mut iter = rest.char_indices();
        let cur = iter.next().map(|(i, c)| (i, c, FastKind::classify(c)));
        Self { rest, iter, cur }
    }

    #[inline]
    fn pos(&self) -> usize {
        self.cur.map_or(self.rest.len(), |(i, _, _)| i)
    }

    /// Consume one verified fast non-space word grapheme `(start_idx, byte_len, cell_width)`.
    /// Returns `None` without advancing if the current char is space, break, EOF, or complex.
    #[inline]
    fn next_word_grapheme(&mut self) -> Option<(usize, usize, usize)> {
        let (idx, c, kind) = self.cur?;
        match kind {
            FastKind::Wide | FastKind::Narrow | FastKind::AsciiWord => {
                let w = match kind {
                    FastKind::Wide => 2,
                    _ => 1,
                };
                let next_iter = self.iter.clone();
                let next = self
                    .iter
                    .next()
                    .map(|(i, nc)| (i, nc, FastKind::classify(nc)));
                if matches!(c, '\u{3041}'..='\u{3096}' | '\u{30A1}'..='\u{30FA}') {
                    if let Some((_, mark @ ('\u{3099}' | '\u{309A}'), _)) = next {
                        let after = self
                            .iter
                            .next()
                            .map(|(i, nc)| (i, nc, FastKind::classify(nc)));
                        if after.is_none_or(|(_, _, k)| k.is_safe_boundary()) {
                            let len = c.len_utf8() + mark.len_utf8();
                            self.cur = after;
                            return Some((idx, len, 2));
                        }
                        self.iter = next_iter;
                        return None;
                    }
                }
                if next.is_none_or(|(_, _, k)| k.is_safe_boundary()) {
                    self.cur = next;
                    return Some((idx, c.len_utf8(), w));
                }
                self.iter = next_iter;
                None
            }
            FastKind::HangulL => {
                let saved_iter = self.iter.clone();
                let Some((_, v)) = self.iter.next() else {
                    self.iter = saved_iter;
                    return None;
                };
                if !('\u{1161}'..='\u{1175}').contains(&v) {
                    self.iter = saved_iter;
                    return None;
                }
                let mut len = c.len_utf8() + v.len_utf8();
                let mut after = self.iter.next();
                if let Some((_, t)) = after {
                    if ('\u{11A8}'..='\u{11C2}').contains(&t) {
                        len += t.len_utf8();
                        after = self.iter.next();
                    }
                }
                let next = after.map(|(i, nc)| (i, nc, FastKind::classify(nc)));
                if next.is_none_or(|(_, _, k)| k.is_safe_boundary()) {
                    self.cur = next;
                    return Some((idx, len, 2));
                }
                self.iter = saved_iter;
                None
            }
            FastKind::AsciiSpace | FastKind::AsciiBreak | FastKind::Other => None,
        }
    }

    /// Consume one verified ASCII space if followed by a safe boundary.
    #[inline]
    fn next_space(&mut self) -> Option<usize> {
        let (idx, _, FastKind::AsciiSpace) = self.cur? else {
            return None;
        };
        let saved_iter = self.iter.clone();
        let next = self
            .iter
            .next()
            .map(|(i, nc)| (i, nc, FastKind::classify(nc)));
        if next.is_none_or(|(_, _, k)| k.is_safe_boundary()) {
            self.cur = next;
            Some(idx)
        } else {
            self.iter = saved_iter;
            None
        }
    }
}

#[inline]
fn push_spaces(line: &mut Line, mut count: usize, style: Style) {
    while count > 0 {
        let chunk = count.min(SPACES.len());
        line.push_sized(&SPACES[..chunk], style, chunk);
        count -= chunk;
    }
}

#[inline]
fn push_dashes(line: &mut Line, mut count: usize, style: Style) {
    const DASH_COUNT: usize = DASHES.len() / 3;
    while count > 0 {
        let chunk = count.min(DASH_COUNT);
        line.push_sized(&DASHES[..chunk * 3], style, chunk);
        count -= chunk;
    }
}

#[inline]
fn has_unsafe_byte_hint(text: &str) -> bool {
    text.bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == 0xc2 || b == 0xe2)
}

#[inline]
fn safe_link<'a>(text: CowStr<'a>) -> CowStr<'a> {
    if !has_unsafe_byte_hint(&text) || !text.chars().any(unsafe_char) {
        text
    } else {
        safe_text(&text).into()
    }
}

#[inline]
fn strip_ascii_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&text[prefix.len()..])
    } else {
        None
    }
}

/// Validate a link destination for safe OSC 8 emission.
/// Only permits `http://`, `https://`, and `mailto:` targets with no control,
/// whitespace, or bidi characters.
fn clickable_href(raw: &str, email: bool) -> Option<Arc<str>> {
    const MAX_URL_BYTES: usize = 2048;
    if raw.is_empty()
        || !raw.bytes().all(|b| b > 0x20 && b != 0x7f)
        || (has_unsafe_byte_hint(raw) && raw.chars().any(unsafe_char))
    {
        return None;
    }
    if email && strip_ascii_prefix_ignore_case(raw, "mailto:").is_none() {
        if raw.len() + "mailto:".len() > MAX_URL_BYTES {
            return None;
        }
        return Some(Arc::from(format!("mailto:{raw}")));
    }
    if raw.len() > MAX_URL_BYTES {
        return None;
    }
    let rest = strip_ascii_prefix_ignore_case(raw, "https://")
        .or_else(|| strip_ascii_prefix_ignore_case(raw, "http://"))
        .or_else(|| strip_ascii_prefix_ignore_case(raw, "mailto:"))?;
    if rest.is_empty() {
        return None;
    }
    Some(Arc::from(raw))
}

#[inline]
fn fnv1a(bytes: &[u8]) -> usize {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash as usize
}

#[inline]
fn convert_syntect_style(style: syntect::highlighting::Style) -> Style {
    Style {
        foreground: Some(Color::Rgb {
            r: style.foreground.r,
            g: style.foreground.g,
            b: style.foreground.b,
        }),
        bold: style.font_style.contains(FontStyle::BOLD),
        italic: style.font_style.contains(FontStyle::ITALIC),
        underline: style.font_style.contains(FontStyle::UNDERLINE),
        ..Style::default()
    }
}

fn word_width(text: &str, limit: usize) -> usize {
    let bytes = text.as_bytes();
    let ascii = printable_prefix(&bytes[..bytes.len().min(limit.saturating_add(1))], b'!');
    if ascii > limit
        || ascii == bytes.len()
        || (bytes[ascii].is_ascii_whitespace() && bytes.get(ascii + 1).is_none_or(u8::is_ascii))
    {
        return ascii;
    }
    // ASCII letters and spaces can share a grapheme with a combining mark.
    let mut boundary = ascii.saturating_sub(1);
    let mut width = boundary;
    if boundary == 0 && !bytes[0].is_ascii() {
        let mut fc = FastChars::new(text);
        while let Some((_, _, w)) = fc.next_word_grapheme() {
            width += w;
            boundary = fc.pos();
            if width > limit {
                return width;
            }
        }
        if boundary == text.len()
            || (bytes[boundary].is_ascii_whitespace()
                && bytes.get(boundary + 1).is_none_or(u8::is_ascii))
        {
            return width;
        }
    }
    for grapheme in text[boundary..].graphemes(true) {
        if grapheme.chars().all(char::is_whitespace) {
            break;
        }
        width += UnicodeWidthStr::width(grapheme);
        if width > limit {
            break;
        }
    }
    width
}

struct Run<'a> {
    text: CowStr<'a>,
    cursor: usize,
    style: Style,
    link_id: u32,
    literal: bool,
    source: usize,
    exact_offset: bool,
    word_start: bool,
}

impl<'a> Run<'a> {
    #[inline]
    fn new(
        text: CowStr<'a>,
        style: Style,
        literal: bool,
        source: usize,
        exact_offset: bool,
    ) -> Self {
        Self::new_linked(text, style, 0, literal, source, exact_offset)
    }

    #[inline]
    fn new_linked(
        text: CowStr<'a>,
        style: Style,
        link_id: u32,
        literal: bool,
        source: usize,
        exact_offset: bool,
    ) -> Self {
        Self {
            text,
            cursor: 0,
            style,
            link_id,
            literal,
            source,
            exact_offset,
            word_start: true,
        }
    }
}

struct LinkEntry<'a> {
    display: CowStr<'a>,
    link_id: u32,
    is_image: bool,
}

struct CodeInput<'a> {
    text: CowStr<'a>,
    cursor: usize,
    source: usize,
}

struct SyntaxHighlighter {
    parse_state: ParseState,
    highlight_state: HighlightState,
}

enum CodeMode {
    Plain(Style),
    Syntax(Box<SyntaxHighlighter>),
}

struct CodeState {
    mode: CodeMode,
    header: bool,
}

struct HighlightCacheEntry {
    line: String,
    before_parse: ParseState,
    before_hl: HighlightState,
    after_parse: ParseState,
    after_hl: HighlightState,
    spans: Vec<(Style, usize)>,
}

struct Table {
    widths: Vec<usize>,
    alignments: Vec<Alignment>,
    cells: Vec<Vec<Line>>,
    cell: usize,
    active: bool,
    source: usize,
}

struct List {
    next: Option<u64>,
    indent: usize,
}

pub struct Renderer<'a> {
    parser: OffsetIter<'a>,
    width: usize,
    highlight: bool,
    runs: VecDeque<Run<'a>>,
    ready: VecDeque<Line>,
    line: Line,
    prefix_width: usize,
    styles: Vec<Style>,
    lists: Vec<List>,
    quotes: usize,
    marker: Option<Cow<'static, str>>,
    code: Option<CodeState>,
    code_input: Option<CodeInput<'a>>,
    highlight_cache: Vec<Option<Box<HighlightCacheEntry>>>,
    links: Vec<LinkEntry<'a>>,
    link_pool: Vec<Arc<str>>,
    table_cell: usize,
    table: Option<Table>,
    position: usize,
    finished: bool,
    blank: bool,
}

impl<'a> Renderer<'a> {
    pub fn new(markdown: &'a str, width: usize, highlight: bool) -> Self {
        let options = Options::ENABLE_TABLES
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES;
        Self {
            parser: Parser::new_ext(markdown, options).into_offset_iter(),
            width: width.max(1),
            highlight,
            runs: VecDeque::new(),
            ready: VecDeque::new(),
            line: Line::default(),
            prefix_width: 0,
            styles: vec![Style::default()],
            lists: Vec::new(),
            quotes: 0,
            marker: None,
            code: None,
            code_input: None,
            highlight_cache: Vec::new(),
            links: Vec::new(),
            link_pool: Vec::new(),
            table_cell: 0,
            table: None,
            position: 0,
            finished: false,
            blank: true,
        }
    }

    #[inline]
    fn style(&self) -> Style {
        *self.styles.last().expect("base style always present")
    }

    #[inline]
    fn push_style(&mut self, change: impl FnOnce(&mut Style)) {
        let mut style = self.style();
        change(&mut style);
        self.styles.push(style);
    }

    #[inline]
    fn pop_style(&mut self) {
        if self.styles.len() > 1 {
            self.styles.pop();
        }
    }

    #[inline]
    fn active_link_id(&self) -> u32 {
        if self.links.is_empty() {
            return 0;
        }
        self.links
            .iter()
            .rev()
            .find(|entry| !entry.is_image)
            .or_else(|| self.links.last())
            .map_or(0, |entry| entry.link_id)
    }

    fn intern_href(&mut self, href: Option<Arc<str>>) -> u32 {
        let Some(url) = href else {
            return 0;
        };
        self.link_pool.push(url);
        self.link_pool.len() as u32
    }

    #[inline]
    fn run_linked(
        &mut self,
        text: CowStr<'a>,
        style: Style,
        link_id: u32,
        literal: bool,
        source: usize,
        exact: bool,
    ) {
        self.runs.push_back(Run::new_linked(
            text, style, link_id, literal, source, exact,
        ));
    }

    #[inline]
    fn run(&mut self, text: CowStr<'a>, style: Style, literal: bool, source: usize, exact: bool) {
        let link_id = self.active_link_id();
        self.run_linked(text, style, link_id, literal, source, exact);
    }

    #[inline]
    fn generated(&mut self, text: impl Into<CowStr<'a>>, style: Style) {
        self.run(text.into(), style, false, self.position, false);
    }

    fn prefix(&mut self) {
        if !self.line.spans.is_empty() {
            return;
        }
        self.line.source = self.position;
        if self.table.as_ref().is_some_and(|table| table.active) {
            self.prefix_width = 0;
            return;
        }
        if self.quotes == 0 && self.lists.is_empty() && self.marker.is_none() {
            self.prefix_width = 0;
            if self.code.as_ref().is_some_and(|code| !code.header) && self.width > 1 {
                let (prefix, width) = if self.width > 2 {
                    ("│ ", 2)
                } else {
                    ("│", 1)
                };
                self.line.push_sized(prefix, MUTED, width);
                self.prefix_width = width;
            }
            return;
        }
        let max_width = self.width.saturating_sub(1);
        let quote_count = self.quotes.min(self.width / 2);
        let indent: usize = self.lists.iter().map(|list| list.indent).sum();
        let code_bar = self.code.as_ref().is_some_and(|code| !code.header);
        let marker = self.marker.take();
        let (spaces, marker_width) = if let Some(ref marker) = marker {
            let preceding = indent.saturating_sub(self.lists.last().map_or(0, |list| list.indent));
            let mw = if marker.as_ref() == "• " {
                2
            } else {
                marker.len()
            };
            (preceding.min(self.width), mw)
        } else {
            (indent.min(self.width), 0)
        };
        let total_width = quote_count * 2 + spaces + marker_width + if code_bar { 2 } else { 0 };
        let byte_cap = quote_count * 4
            + spaces
            + marker.as_ref().map_or(0, |m| m.len())
            + if code_bar { 4 } else { 0 };
        let mut prefix = String::with_capacity(byte_cap);
        for _ in 0..quote_count {
            prefix.push_str("│ ");
        }
        let mut rem_spaces = spaces;
        while rem_spaces > 0 {
            let chunk = rem_spaces.min(SPACES.len());
            prefix.push_str(&SPACES[..chunk]);
            rem_spaces -= chunk;
        }
        if let Some(ref marker) = marker {
            prefix.push_str(marker);
        }
        if code_bar {
            prefix.push_str("│ ");
        }
        if total_width <= max_width {
            self.prefix_width = total_width;
            if !prefix.is_empty() {
                self.line.push_owned(prefix, MUTED, total_width);
            }
        } else {
            // Deep nesting must leave at least one cell available for content.
            let prefix = truncate(&prefix, max_width);
            self.prefix_width = UnicodeWidthStr::width(prefix.as_str());
            if !prefix.is_empty() {
                self.line.push_owned(prefix, MUTED, self.prefix_width);
            }
        }
    }

    fn flush(&mut self, force: bool) {
        if force || self.line.width > self.prefix_width {
            let line = std::mem::take(&mut self.line);
            if let Some(table) = self.table.as_mut().filter(|table| table.active) {
                table.cells[table.cell].push(line);
            } else {
                self.blank = line.spans.is_empty();
                self.ready.push_back(line);
            }
        } else {
            self.line = Line::default();
        }
        self.prefix_width = 0;
    }

    fn gap(&mut self) {
        self.flush(false);
        if !self.blank {
            self.ready.push_back(Line::with_capacity(0, self.position));
            self.blank = true;
        }
    }

    /// Consume text up to a row boundary, retaining the run cursor when wrapping.
    fn advance(&mut self) {
        if self
            .runs
            .front()
            .is_some_and(|run| run.cursor == run.text.len())
        {
            self.runs.pop_front();
            return;
        }
        self.prefix();
        let width = self
            .table
            .as_ref()
            .filter(|table| table.active)
            .map_or(self.width, |table| table.widths[table.cell]);
        let run = self.runs.front_mut().expect("nonempty run queue");
        let mut rest = &run.text[run.cursor..];
        let mut bytes = rest.as_bytes();
        let available = width.saturating_sub(self.line.width);

        // Fast path 1: printable ASCII (whole-line scan in prose, SWAR chunk in literal).
        if available > 0 && (b' '..=b'~').contains(&bytes[0]) {
            if run.literal {
                let source = run.source + if run.exact_offset { run.cursor } else { 0 };
                let mut length = printable_prefix(&bytes[..bytes.len().min(available)], b' ');
                if bytes.get(length).is_some_and(|byte| !byte.is_ascii()) {
                    length = length.saturating_sub(1);
                }
                if length > 0 {
                    if self.line.width == self.prefix_width {
                        self.line.source = source;
                    }
                    if run.link_id == 0 {
                        self.line.push_sized(&rest[..length], run.style, length);
                    } else {
                        self.line.push_sized_linked(
                            &rest[..length],
                            run.style,
                            length,
                            &self.link_pool[(run.link_id - 1) as usize],
                        );
                    }
                    run.cursor += length;
                    run.word_start = bytes[length - 1] == b' ';
                    self.position = source + if run.exact_offset { length - 1 } else { 0 };
                    if run.cursor < run.text.len() {
                        let tail = &run.text.as_bytes()[run.cursor..];
                        let nl = if tail.starts_with(b"\r\n") {
                            2
                        } else if tail.starts_with(b"\n") {
                            1
                        } else {
                            0
                        };
                        if nl > 0 {
                            self.position =
                                run.source + if run.exact_offset { run.cursor } else { 0 };
                            run.cursor += nl;
                            run.word_start = true;
                            if run.cursor == run.text.len() {
                                self.runs.pop_front();
                            }
                            self.flush(true);
                            if let Some(code) = self.code.as_mut() {
                                code.header = false;
                            }
                            return;
                        }
                    } else {
                        self.runs.pop_front();
                    }
                    return;
                }
            } else {
                // Skip leading ASCII spaces at the start of an empty line.
                if self.line.width == self.prefix_width && bytes[0] == b' ' {
                    let mut spaces = bytes.iter().take_while(|&&b| b == b' ').count();
                    if bytes.get(spaces).is_some_and(|b| !b.is_ascii()) {
                        spaces = spaces.saturating_sub(1);
                    }
                    if spaces > 0 {
                        let source = run.source + if run.exact_offset { run.cursor } else { 0 };
                        self.line.source = source;
                        self.position = source + if run.exact_offset { spaces - 1 } else { 0 };
                        run.cursor += spaces;
                        run.word_start = true;
                        if run.cursor == run.text.len() {
                            self.runs.pop_front();
                            return;
                        }
                        rest = &run.text[run.cursor..];
                        bytes = rest.as_bytes();
                    }
                }
                if (b' '..=b'~').contains(&bytes[0]) {
                    let source = run.source + if run.exact_offset { run.cursor } else { 0 };
                    let capacity = width - self.prefix_width;
                    let mut pos = 0usize;
                    let mut cur_width = self.line.width;
                    let mut word_start = run.word_start;
                    let mut wrapped = false;
                    while pos < bytes.len() && cur_width < width {
                        let b = bytes[pos];
                        if !(b' '..=b'~').contains(&b) {
                            break;
                        }
                        if b == b' ' {
                            let rem = width - cur_width;
                            let max_end = bytes.len().min(pos + rem);
                            let mut end = pos + 1;
                            while end < max_end && bytes[end] == b' ' {
                                end += 1;
                            }
                            if bytes.get(end).is_some_and(|nb| !nb.is_ascii()) {
                                end -= 1;
                                if end == pos {
                                    break;
                                }
                            }
                            cur_width += end - pos;
                            pos = end;
                            word_start = true;
                        } else {
                            let rem = width - cur_width;
                            let max_word = bytes.len().min(pos + capacity + 1);
                            let word_len = printable_prefix(&bytes[pos..max_word], b'!');
                            let end = pos + word_len;
                            let safe_boundary = word_len > capacity
                                || end == bytes.len()
                                || (bytes[end].is_ascii_whitespace()
                                    && bytes.get(end + 1).is_none_or(u8::is_ascii));
                            if !safe_boundary {
                                if word_start && cur_width > self.prefix_width {
                                    break;
                                }
                                let mut take = word_len.min(rem);
                                if bytes.get(pos + take).is_some_and(|nb| !nb.is_ascii()) {
                                    take = take.saturating_sub(1);
                                }
                                if take > 0 {
                                    cur_width += take;
                                    pos += take;
                                    word_start = false;
                                }
                                break;
                            }
                            if word_start
                                && cur_width > self.prefix_width
                                && word_len <= capacity
                                && word_len > rem
                            {
                                wrapped = true;
                                break;
                            }
                            let take = word_len.min(rem);
                            cur_width += take;
                            pos += take;
                            word_start = false;
                        }
                    }
                    if pos > 0 {
                        if self.line.width == self.prefix_width {
                            self.line.source = source;
                        }
                        if run.link_id == 0 {
                            self.line.push_sized(&rest[..pos], run.style, pos);
                        } else {
                            self.line.push_sized_linked(
                                &rest[..pos],
                                run.style,
                                pos,
                                &self.link_pool[(run.link_id - 1) as usize],
                            );
                        }
                        run.cursor += pos;
                        run.word_start = word_start;
                        self.position = source + if run.exact_offset { pos - 1 } else { 0 };
                        if wrapped {
                            self.position = source + if run.exact_offset { pos } else { 0 };
                            if run.cursor == run.text.len() {
                                self.runs.pop_front();
                            }
                            self.flush(false);
                            return;
                        }
                        if cur_width == width && self.line.width > self.prefix_width {
                            if bytes.get(pos) == Some(&b' ')
                                && bytes.get(pos + 1).is_none_or(u8::is_ascii)
                            {
                                self.position = source + if run.exact_offset { pos } else { 0 };
                                run.cursor += 1;
                                run.word_start = true;
                                if run.cursor == run.text.len() {
                                    self.runs.pop_front();
                                }
                                self.flush(false);
                                return;
                            }
                            if bytes.get(pos).is_some_and(|b| (b'!'..=b'~').contains(b)) {
                                self.position = source + if run.exact_offset { pos } else { 0 };
                                self.flush(false);
                                return;
                            }
                        }
                        if run.cursor == run.text.len() {
                            self.runs.pop_front();
                        }
                        return;
                    } else if wrapped {
                        self.position = source;
                        self.flush(false);
                        return;
                    }
                }
            }
        }

        let source = run.source + if run.exact_offset { run.cursor } else { 0 };
        if self.line.width == self.prefix_width {
            self.line.source = source;
        }
        self.position = source;

        // Fast newline check without constructing a grapheme iterator.
        if bytes[0] == b'\n' || (bytes[0] == b'\r' && bytes.get(1) == Some(&b'\n')) {
            let nl = if bytes[0] == b'\r' { 2 } else { 1 };
            run.cursor += nl;
            run.word_start = true;
            let literal = run.literal;
            let style = run.style;
            let link_id = run.link_id;
            if run.cursor == run.text.len() {
                self.runs.pop_front();
            }
            if literal {
                self.flush(true);
                if let Some(code) = self.code.as_mut() {
                    code.header = false;
                }
            } else if self.line.width > self.prefix_width {
                if link_id == 0 {
                    self.line.push_sized(" ", style, 1);
                } else {
                    self.line.push_sized_linked(
                        " ",
                        style,
                        1,
                        &self.link_pool[(link_id - 1) as usize],
                    );
                }
            }
            return;
        }

        // Fast path 2: single-decode whole-line scan for verified fast Unicode runs
        // (CJK, Hangul syllables, decomposed Hangul Jamo, Kana + dakuten, Latin/Greek/
        // Cyrillic/Hebrew/Arabic, and interleaved ASCII words/spaces).
        if available > 0 && !bytes[0].is_ascii() {
            let capacity = width - self.prefix_width;
            let mut fc = FastChars::new(rest);
            let mut commit_len = 0usize;
            let mut commit_cells = 0usize;
            let mut commit_last = 0usize;
            let mut commit_word_start = run.word_start;
            let mut cur_width = self.line.width;
            let mut wrapped = false;

            while cur_width < width {
                let Some((_, _, kind)) = fc.cur else {
                    break;
                };
                if kind == FastKind::AsciiSpace {
                    if run.literal {
                        let Some(idx) = fc.next_space() else {
                            break;
                        };
                        commit_len = idx + 1;
                        commit_cells += 1;
                        commit_last = idx;
                        commit_word_start = true;
                        cur_width += 1;
                        continue;
                    }
                    let mut consumed_space = false;
                    while cur_width < width {
                        let Some(idx) = fc.next_space() else {
                            break;
                        };
                        commit_len = idx + 1;
                        commit_cells += 1;
                        commit_last = idx;
                        commit_word_start = true;
                        cur_width += 1;
                        consumed_space = true;
                    }
                    if !consumed_space {
                        break;
                    }
                    continue;
                }

                let rem = width - cur_width;
                let need_wrap = !run.literal && commit_word_start && cur_width > self.prefix_width;
                let mut w_fit_len = commit_len;
                let mut w_fit_cells = 0usize;
                let mut w_fit_last = commit_last;
                let mut w_total_cells = 0usize;
                let mut any_in_word = false;

                if !need_wrap {
                    while let Some((idx, glen, gw)) = fc.next_word_grapheme() {
                        if w_fit_cells + gw > rem {
                            any_in_word = true;
                            break;
                        }
                        any_in_word = true;
                        w_fit_cells += gw;
                        w_fit_len = idx + glen;
                        w_fit_last = idx;
                    }
                    if w_fit_cells > 0 {
                        commit_len = w_fit_len;
                        commit_cells += w_fit_cells;
                        commit_last = w_fit_last;
                        commit_word_start = false;
                        cur_width += w_fit_cells;
                    }
                    if !any_in_word || cur_width >= width || fc.pos() != commit_len {
                        break;
                    }
                    if !matches!(fc.cur, Some((_, _, FastKind::AsciiSpace))) {
                        break;
                    }
                } else {
                    while let Some((idx, glen, gw)) = fc.next_word_grapheme() {
                        any_in_word = true;
                        if w_total_cells == w_fit_cells && w_fit_cells + gw <= rem {
                            w_fit_cells += gw;
                            w_fit_len = idx + glen;
                            w_fit_last = idx;
                        }
                        w_total_cells += gw;
                        if w_total_cells > capacity {
                            break;
                        }
                    }
                    if !any_in_word {
                        break;
                    }
                    let stopped = fc.pos();
                    let word_ended = match fc.cur {
                        None => true,
                        Some((_, _, FastKind::AsciiSpace | FastKind::AsciiBreak)) => {
                            bytes.get(stopped + 1).is_none_or(u8::is_ascii)
                        }
                        _ => false,
                    };
                    let should_wrap = if w_total_cells > capacity {
                        false
                    } else if word_ended {
                        w_total_cells > rem
                    } else {
                        let extra = word_width(&rest[stopped..], capacity - w_total_cells);
                        w_total_cells + extra <= capacity && w_total_cells + extra > rem
                    };
                    if should_wrap {
                        wrapped = true;
                        break;
                    }
                    if w_fit_cells > 0 {
                        commit_len = w_fit_len;
                        commit_cells += w_fit_cells;
                        commit_last = w_fit_last;
                        commit_word_start = false;
                        cur_width += w_fit_cells;
                        if stopped == commit_len
                            && matches!(fc.cur, Some((_, _, FastKind::AsciiSpace)))
                        {
                            continue;
                        }
                    } else {
                        // First cluster did not fit in `rem` (e.g. 2-cell char in 1 cell) and word > capacity.
                        wrapped = true;
                    }
                    break;
                }
            }

            if commit_len > 0 {
                if run.link_id == 0 {
                    self.line
                        .push_sized(&rest[..commit_len], run.style, commit_cells);
                } else {
                    self.line.push_sized_linked(
                        &rest[..commit_len],
                        run.style,
                        commit_cells,
                        &self.link_pool[(run.link_id - 1) as usize],
                    );
                }
                run.cursor += commit_len;
                run.word_start = commit_word_start;
                self.position = source + if run.exact_offset { commit_last } else { 0 };
                if wrapped {
                    self.position = source + if run.exact_offset { commit_len } else { 0 };
                    if run.cursor == run.text.len() {
                        self.runs.pop_front();
                    }
                    self.flush(false);
                    return;
                }
                if !run.literal
                    && cur_width == width
                    && self.line.width > self.prefix_width
                    && bytes.get(commit_len) == Some(&b' ')
                    && bytes.get(commit_len + 1).is_none_or(u8::is_ascii)
                {
                    self.position = source + if run.exact_offset { commit_len } else { 0 };
                    run.cursor += 1;
                    run.word_start = true;
                    if run.cursor == run.text.len() {
                        self.runs.pop_front();
                    }
                    self.flush(false);
                    return;
                }
                if run.cursor == run.text.len() {
                    self.runs.pop_front();
                }
                return;
            } else if wrapped {
                self.flush(false);
                return;
            }
        }

        // Fast path 3: general Unicode grapheme batching with single-pass word-wrap lookahead.
        if available > 0 && (!bytes[0].is_ascii() || bytes.get(1).is_some_and(|b| !b.is_ascii())) {
            let capacity = width - self.prefix_width;
            let need_wrap_check =
                !run.literal && run.word_start && self.line.width > self.prefix_width;
            let mut fit_len = 0usize;
            let mut fit_cells = 0usize;
            let mut fit_last = 0usize;
            let mut first_anchor = 0usize;
            let mut total_cells = 0usize;
            let mut hit_unsafe = false;
            let mut any_non_ws = false;
            for (index, part) in rest.grapheme_indices(true) {
                if part.chars().all(char::is_whitespace) {
                    break;
                }
                any_non_ws = true;
                let has_unsafe = has_unsafe_byte_hint(part) && part.chars().any(unsafe_char);
                let size = UnicodeWidthStr::width(part);
                if has_unsafe {
                    hit_unsafe = true;
                }
                if !hit_unsafe && fit_len == index && fit_cells + size <= available {
                    if self.line.width == self.prefix_width && fit_cells == 0 {
                        first_anchor = index;
                    }
                    fit_cells += size;
                    fit_len = index + part.len();
                    fit_last = index;
                }
                total_cells += size;
                if need_wrap_check {
                    if total_cells > capacity {
                        break;
                    }
                } else {
                    if fit_len != index + part.len() {
                        break;
                    }
                    if bytes.get(fit_len).is_some_and(u8::is_ascii) {
                        break;
                    }
                    if fit_len > 0
                        && rest[fit_len..]
                            .chars()
                            .next()
                            .is_some_and(|c| standalone_width(c) > 0 || is_hangul_l(c))
                    {
                        break;
                    }
                }
            }
            if any_non_ws {
                if need_wrap_check && total_cells <= capacity && total_cells > available {
                    self.flush(false);
                    return;
                }
                if fit_len > 0 {
                    if self.line.width == self.prefix_width {
                        self.line.source = source + if run.exact_offset { first_anchor } else { 0 };
                    }
                    if run.link_id == 0 {
                        self.line.push_sized(&rest[..fit_len], run.style, fit_cells);
                    } else {
                        self.line.push_sized_linked(
                            &rest[..fit_len],
                            run.style,
                            fit_cells,
                            &self.link_pool[(run.link_id - 1) as usize],
                        );
                    }
                    run.cursor += fit_len;
                    run.word_start = false;
                    self.position = source + if run.exact_offset { fit_last } else { 0 };
                    if run.cursor == run.text.len() {
                        self.runs.pop_front();
                    }
                    return;
                }
            }
        }

        // General single-grapheme fallback (controls, tabs, whitespace, available == 0, oversized glyphs).
        let grapheme = match bytes {
            [b'\r', b'\n', ..] => &rest[..2],
            [first, second, ..] if first.is_ascii() && second.is_ascii() => &rest[..1],
            [_] => rest,
            _ => rest.graphemes(true).next().expect("nonempty run"),
        };
        if !run.literal
            && run.word_start
            && self.line.width > self.prefix_width
            && !grapheme.chars().all(char::is_whitespace)
        {
            let capacity = width - self.prefix_width;
            let ww = word_width(rest, capacity);
            if ww <= capacity && self.line.width + ww > width {
                self.flush(false);
                return;
            }
        }

        let whitespace = grapheme.chars().all(char::is_whitespace);
        let text = if grapheme == "\t" && run.literal {
            let tab = 4 - (self.line.width - self.prefix_width) % 4;
            Cow::Borrowed(&SPACES[..tab])
        } else if has_unsafe_byte_hint(grapheme) && grapheme.chars().any(unsafe_char) {
            Cow::Owned(safe_text(grapheme))
        } else if !run.literal && whitespace {
            Cow::Borrowed(" ")
        } else {
            Cow::Borrowed(grapheme)
        };
        let size = if text.as_ref() == " " {
            1
        } else if text.is_empty() {
            0
        } else {
            UnicodeWidthStr::width(text.as_ref())
        };
        if self.line.width + size > width && self.line.width > self.prefix_width {
            if !run.literal && text == " " {
                run.cursor += grapheme.len();
                run.word_start = true;
                if run.cursor == run.text.len() {
                    self.runs.pop_front();
                }
            }
            self.flush(false);
            return;
        }
        run.cursor += grapheme.len();
        run.word_start = whitespace;
        let style = run.style;
        let literal = run.literal;
        let exhausted = run.cursor == run.text.len();
        if !(!literal && text == " " && self.line.width == self.prefix_width) {
            // Replace text that cannot fit in the available columns.
            if size > width - self.prefix_width {
                if run.link_id == 0 {
                    self.line.push_sized("\u{fffd}", style, 1);
                } else {
                    self.line.push_sized_linked(
                        "\u{fffd}",
                        style,
                        1,
                        &self.link_pool[(run.link_id - 1) as usize],
                    );
                }
            } else if !text.is_empty() {
                if run.link_id == 0 {
                    self.line.push_sized(&text, style, size);
                } else {
                    self.line.push_sized_linked(
                        &text,
                        style,
                        size,
                        &self.link_pool[(run.link_id - 1) as usize],
                    );
                }
            }
        }
        if exhausted {
            self.runs.pop_front();
        }
    }

    fn code_line(&mut self) {
        let input = self.code_input.as_mut().expect("code input present");
        if input.cursor == input.text.len() {
            self.code_input = None;
            return;
        }
        let start = input.cursor;
        let rest = &input.text[start..];
        let mut limit = rest.len().min(HIGHLIGHT_LIMIT);
        while !rest.is_char_boundary(limit) {
            limit -= 1;
        }
        let newline = memchr::memchr(b'\n', &rest.as_bytes()[..limit]);
        let length = newline.map_or(limit, |index| index + 1);
        let text = &rest[..length];
        let source = input.source + start;
        input.cursor += length;
        let code = self.code.as_mut().expect("code state present");
        if newline.is_none() && length < rest.len() {
            // Skip highlighting for lines over HIGHLIGHT_LIMIT bytes.
            code.mode = CodeMode::Plain(CODE);
        }

        // Fast path: common single-row printable ASCII code line with top-level "│ " prefix.
        let fast_row = self.runs.is_empty()
            && self.line.spans.is_empty()
            && !code.header
            && self.quotes == 0
            && self.lists.is_empty()
            && self.marker.is_none()
            && !self.table.as_ref().is_some_and(|table| table.active)
            && self.width > 2
            && newline.is_some()
            && length - 1 <= self.width - 2
            && printable_prefix(&text.as_bytes()[..length - 1], b' ') == length - 1;

        let borrowed = if let CowStr::Borrowed(original) = &input.text {
            Some(*original)
        } else {
            None
        };
        let piece = |slice: &str, offset: usize| -> CowStr<'a> {
            if let Some(original) = borrowed {
                CowStr::Borrowed(&original[start + offset..start + offset + slice.len()])
            } else {
                slice.to_owned().into()
            }
        };

        match &mut code.mode {
            CodeMode::Plain(style) => {
                let style = *style;
                if fast_row {
                    let body = &text[..length - 1];
                    let mut line = Line::with_capacity(if body.is_empty() { 1 } else { 2 }, source);
                    line.push_sized("│ ", MUTED, 2);
                    if !body.is_empty() {
                        line.push_sized(body, style, body.len());
                    }
                    self.position = source + length - 1;
                    self.blank = false;
                    self.ready.push_back(line);
                } else {
                    self.runs
                        .push_back(Run::new(piece(text, 0), style, true, source, true));
                }
            }
            CodeMode::Syntax(hl) => {
                let syntaxes = SYNTAXES.get().expect("initialized syntax set");
                let highlighter = highlighter();
                let mut uncached_spans = None;
                let mut cache_slot = None;
                if text.len() <= HIGHLIGHT_CACHE_MAX_LINE {
                    if self.highlight_cache.is_empty() {
                        self.highlight_cache = (0..HIGHLIGHT_CACHE_SIZE).map(|_| None).collect();
                    }
                    let slot = fnv1a(text.as_bytes()) & (HIGHLIGHT_CACHE_SIZE - 1);
                    let hit = match self.highlight_cache[slot].as_deref() {
                        Some(entry)
                            if entry.line == text
                                && entry.before_parse == hl.parse_state
                                && entry.before_hl == hl.highlight_state =>
                        {
                            hl.parse_state = entry.after_parse.clone();
                            hl.highlight_state = entry.after_hl.clone();
                            true
                        }
                        _ => false,
                    };
                    if hit {
                        cache_slot = Some(slot);
                    } else {
                        let before_parse = hl.parse_state.clone();
                        let before_hl = hl.highlight_state.clone();
                        if let Ok(ops) = hl.parse_state.parse_line(text, syntaxes) {
                            let mut spans: Vec<(Style, usize)> = Vec::new();
                            for (st, part) in HighlightIterator::new(
                                &mut hl.highlight_state,
                                &ops,
                                text,
                                highlighter,
                            ) {
                                let style = convert_syntect_style(st);
                                if let Some(last) = spans.last_mut().filter(|(s, _)| *s == style) {
                                    last.1 += part.len();
                                } else {
                                    spans.push((style, part.len()));
                                }
                            }
                            self.highlight_cache[slot] = Some(Box::new(HighlightCacheEntry {
                                line: text.to_owned(),
                                before_parse,
                                before_hl,
                                after_parse: hl.parse_state.clone(),
                                after_hl: hl.highlight_state.clone(),
                                spans,
                            }));
                            cache_slot = Some(slot);
                        }
                    }
                } else if let Ok(ops) = hl.parse_state.parse_line(text, syntaxes) {
                    let mut spans: Vec<(Style, usize)> = Vec::new();
                    for (st, part) in
                        HighlightIterator::new(&mut hl.highlight_state, &ops, text, highlighter)
                    {
                        let style = convert_syntect_style(st);
                        if let Some(last) = spans.last_mut().filter(|(s, _)| *s == style) {
                            last.1 += part.len();
                        } else {
                            spans.push((style, part.len()));
                        }
                    }
                    uncached_spans = Some(spans);
                }
                let spans_slice = if let Some(slot) = cache_slot {
                    self.highlight_cache[slot]
                        .as_deref()
                        .map(|entry| entry.spans.as_slice())
                } else {
                    uncached_spans.as_deref()
                };
                if let Some(spans) = spans_slice {
                    if fast_row {
                        let mut line = Line::with_capacity(spans.len() + 1, source);
                        line.push_sized("│ ", MUTED, 2);
                        let mut offset = 0;
                        for &(style, len) in spans {
                            let part = &text[offset..offset + len];
                            offset += len;
                            let part = part.strip_suffix('\n').unwrap_or(part);
                            if !part.is_empty() {
                                line.push_sized(part, style, part.len());
                            }
                        }
                        self.position = source + length - 1;
                        self.blank = false;
                        self.ready.push_back(line);
                    } else {
                        let mut offset = 0;
                        for &(style, len) in spans {
                            let part = &text[offset..offset + len];
                            self.runs.push_back(Run::new(
                                piece(part, offset),
                                style,
                                true,
                                source + offset,
                                true,
                            ));
                            offset += len;
                        }
                    }
                } else {
                    self.runs
                        .push_back(Run::new(piece(text, 0), CODE, true, source, true));
                }
            }
        }
    }

    fn table_row(&mut self, header: bool) {
        let table = self.table.as_mut().expect("table present");
        let height = table.cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
        for row in 0..height {
            let mut line = Line::with_capacity(table.widths.len() * 3, table.source);
            for (column, &width) in table.widths.iter().enumerate() {
                if column > 0 {
                    line.push_sized(" │ ", MUTED, 3);
                }
                let cell = table.cells[column].get_mut(row).map(std::mem::take);
                let cell_width = cell.as_ref().map_or(0, |line| line.width);
                let padding = width.saturating_sub(cell_width);
                let before = match table.alignments[column] {
                    Alignment::Right => padding,
                    Alignment::Center => padding / 2,
                    _ => 0,
                };
                if before > 0 {
                    push_spaces(&mut line, before, Style::default());
                }
                if let Some(cell) = cell {
                    line.append(cell);
                }
                if padding > before {
                    push_spaces(&mut line, padding - before, Style::default());
                }
            }
            self.ready.push_back(line);
        }
        if header {
            let mut line = Line::with_capacity(table.widths.len() * 2, table.source);
            for (column, &width) in table.widths.iter().enumerate() {
                if column > 0 {
                    line.push_sized("─┼─", MUTED, 3);
                }
                push_dashes(&mut line, width, MUTED);
            }
            self.ready.push_back(line);
        }
        for cell in &mut table.cells {
            cell.clear();
        }
        self.blank = false;
    }

    fn event(&mut self, event: Event<'a>, range: Range<usize>) {
        self.position = self.position.max(range.start);
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => self.flush(false),
                Tag::Heading { level, .. } => {
                    self.gap();
                    self.push_style(|style| {
                        style.foreground = Some(Color::Cyan);
                        style.bold = true;
                    });
                    let idx = (level as usize).min(HEADING_PREFIXES.len() - 1);
                    self.generated(CowStr::Borrowed(HEADING_PREFIXES[idx]), self.style());
                }
                Tag::BlockQuote(_) => {
                    self.gap();
                    self.quotes += 1;
                }
                Tag::List(start) => {
                    self.flush(false);
                    self.lists.push(List {
                        next: start,
                        indent: 2,
                    });
                }
                Tag::Item => {
                    self.flush(false);
                    if let Some(list) = self.lists.last_mut() {
                        let (marker, indent): (Cow<'static, str>, usize) =
                            if let Some(number) = list.next.as_mut() {
                                let text = format!("{number}. ");
                                *number = number.saturating_add(1);
                                let len = text.len();
                                (Cow::Owned(text), len)
                            } else {
                                (Cow::Borrowed("• "), 2)
                            };
                        list.indent = indent;
                        self.marker = Some(marker);
                    }
                }
                Tag::Emphasis => self.push_style(|style| style.italic = true),
                Tag::Strong => self.push_style(|style| style.bold = true),
                Tag::Strikethrough => self.push_style(|style| style.strike = true),
                Tag::Link {
                    link_type,
                    dest_url,
                    ..
                } => {
                    let link_id =
                        self.intern_href(clickable_href(&dest_url, link_type == LinkType::Email));
                    let display = if link_id != 0 {
                        dest_url
                    } else {
                        safe_link(dest_url)
                    };
                    self.links.push(LinkEntry {
                        display,
                        link_id,
                        is_image: false,
                    });
                    self.push_style(|style| {
                        style.foreground = Some(Color::Blue);
                        style.underline = true;
                    });
                }
                Tag::Image { dest_url, .. } => {
                    let link_id = self.intern_href(clickable_href(&dest_url, false));
                    let display = if link_id != 0 {
                        dest_url
                    } else {
                        safe_link(dest_url)
                    };
                    self.links.push(LinkEntry {
                        display,
                        link_id,
                        is_image: true,
                    });
                    self.push_style(|style| style.dim = true);
                    self.generated(CowStr::Borrowed("[image: "), self.style());
                }
                Tag::CodeBlock(kind) => {
                    self.gap();
                    let language = match kind {
                        CodeBlockKind::Fenced(ref info) => {
                            info.split_whitespace().next().unwrap_or("")
                        }
                        CodeBlockKind::Indented => "",
                    };
                    if language.is_empty() {
                        self.generated(CowStr::Borrowed("┌─ code"), MUTED);
                    } else {
                        self.generated(format!("┌─ {language}"), MUTED);
                    }
                    let mode = if self.highlight {
                        if language.is_empty() {
                            CodeMode::Plain(PLAIN_CODE)
                        } else {
                            let syntaxes = SYNTAXES.get_or_init(SyntaxSet::load_defaults_newlines);
                            match syntaxes.find_syntax_by_token(language) {
                                Some(syntax) if syntax.name != "Plain Text" => {
                                    let hl = highlighter();
                                    CodeMode::Syntax(Box::new(SyntaxHighlighter {
                                        parse_state: ParseState::new(syntax),
                                        highlight_state: HighlightState::new(hl, ScopeStack::new()),
                                    }))
                                }
                                _ => CodeMode::Plain(PLAIN_CODE),
                            }
                        }
                    } else {
                        CodeMode::Plain(CODE)
                    };
                    // The header must be flushed after its queued text is consumed.
                    self.run(CowStr::Borrowed("\n"), MUTED, true, range.start, false);
                    self.code = Some(CodeState { mode, header: true });
                }
                Tag::Table(alignments) => {
                    self.gap();
                    let count = alignments.len();
                    // Small screens and nested tables use a flowing layout.
                    // Normal tables buffer just one row and wrap cells to fit.
                    if count > 0
                        && self.quotes == 0
                        && self.lists.is_empty()
                        && self.width
                            >= count
                                .saturating_mul(4)
                                .saturating_add(count.saturating_sub(1).saturating_mul(3))
                    {
                        let available = self.width - (count - 1) * 3;
                        let widths = (0..count)
                            .map(|i| available / count + usize::from(i < available % count))
                            .collect();
                        self.table = Some(Table {
                            widths,
                            alignments,
                            cells: vec![Vec::new(); count],
                            cell: 0,
                            active: false,
                            source: range.start,
                        });
                    }
                }
                Tag::TableHead => {
                    self.table_cell = 0;
                    self.push_style(|style| {
                        style.bold = true;
                        style.foreground = Some(Color::Cyan);
                    });
                }
                Tag::TableRow => {
                    self.flush(false);
                    self.table_cell = 0;
                    if let Some(table) = self.table.as_mut() {
                        table.source = range.start;
                    }
                }
                Tag::TableCell => {
                    if let Some(table) = self.table.as_mut() {
                        table.cell = self.table_cell.min(table.widths.len() - 1);
                        table.active = true;
                    } else if self.table_cell > 0 {
                        self.generated(CowStr::Borrowed(" │ "), MUTED);
                    }
                    self.table_cell += 1;
                }
                Tag::FootnoteDefinition(label) => {
                    self.gap();
                    self.generated(format!("[{label}] "), ACCENT);
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => {
                    if self.lists.is_empty() {
                        self.gap();
                    } else {
                        self.flush(false);
                    }
                }
                TagEnd::Heading(_) => {
                    self.flush(false);
                    self.pop_style();
                    self.gap();
                }
                TagEnd::BlockQuote(_) => {
                    self.flush(false);
                    self.quotes = self.quotes.saturating_sub(1);
                    self.gap();
                }
                TagEnd::List(_) => {
                    self.flush(false);
                    self.lists.pop();
                    if self.lists.is_empty() {
                        self.gap();
                    }
                }
                TagEnd::Item => {
                    self.flush(false);
                    self.marker = None;
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => self.pop_style(),
                TagEnd::Link | TagEnd::Image => {
                    if tag == TagEnd::Image {
                        self.generated(CowStr::Borrowed("]"), self.style());
                    }
                    self.pop_style();
                    if let Some(entry) = self.links.pop() {
                        if !entry.display.is_empty() {
                            let width = self
                                .table
                                .as_ref()
                                .filter(|table| table.active)
                                .map_or(self.width, |table| table.widths[table.cell]);
                            let disp = entry.display.as_ref();
                            let disp_len = disp.len();
                            let paren_len = disp_len + 2;
                            if self.runs.is_empty()
                                && printable_prefix(disp.as_bytes(), b'!') == disp_len
                            {
                                self.prefix();
                                let need_space = self.line.width > self.prefix_width;
                                let total_len = paren_len + usize::from(need_space);
                                if self.line.width + total_len <= width {
                                    let mut text = String::with_capacity(total_len);
                                    if need_space {
                                        text.push(' ');
                                    }
                                    text.push('(');
                                    text.push_str(disp);
                                    text.push(')');
                                    if entry.link_id != 0 {
                                        let url = Arc::clone(
                                            &self.link_pool[(entry.link_id - 1) as usize],
                                        );
                                        self.line.push_owned_linked(
                                            text,
                                            MUTED,
                                            total_len,
                                            Some(url),
                                        );
                                    } else {
                                        self.line.push_owned(text, MUTED, total_len);
                                    }
                                    return;
                                }
                            }
                            let mut text = String::with_capacity(paren_len + 1);
                            text.push_str(" (");
                            text.push_str(disp);
                            text.push(')');
                            self.run_linked(
                                text.into(),
                                MUTED,
                                entry.link_id,
                                false,
                                self.position,
                                false,
                            );
                        }
                    }
                }
                TagEnd::CodeBlock => {
                    self.flush(false);
                    self.code = None;
                    self.generated(CowStr::Borrowed("└─"), MUTED);
                    self.run(CowStr::Borrowed("\n"), MUTED, true, range.start, false);
                }
                TagEnd::TableHead => {
                    self.flush(false);
                    self.pop_style();
                    if self.table.is_some() {
                        self.table_row(true);
                    } else {
                        let count = self.width.min(60);
                        self.generated(CowStr::Borrowed(&DASHES[..count * 3]), MUTED);
                        self.run(CowStr::Borrowed("\n"), MUTED, true, range.start, false);
                    }
                }
                TagEnd::TableCell => {
                    self.flush(false);
                    if let Some(table) = self.table.as_mut() {
                        table.active = false;
                    }
                }
                TagEnd::TableRow => {
                    self.flush(false);
                    if self.table.is_some() {
                        self.table_row(false);
                    }
                }
                TagEnd::Table => {
                    self.table = None;
                    self.gap();
                }
                TagEnd::FootnoteDefinition => self.gap(),
                _ => {}
            },
            Event::Text(text) => {
                if self.code.is_some() {
                    self.code_input = Some(CodeInput {
                        text,
                        cursor: 0,
                        source: range.start,
                    });
                } else {
                    let exact = text.len() == range.len();
                    self.run(text, self.style(), false, range.start, exact);
                }
            }
            Event::Code(text) => self.run(text, CODE, false, range.start, false),
            Event::Html(text) | Event::InlineHtml(text) => {
                self.run(text, MUTED, true, range.start, true)
            }
            Event::SoftBreak => {
                if self.runs.is_empty() && self.line.width > self.prefix_width {
                    let width = self
                        .table
                        .as_ref()
                        .filter(|table| table.active)
                        .map_or(self.width, |table| table.widths[table.cell]);
                    if self.line.width < width {
                        let style = self.style();
                        let link_id = self.active_link_id();
                        if link_id == 0 {
                            self.line.push_sized(" ", style, 1);
                        } else {
                            self.line.push_sized_linked(
                                " ",
                                style,
                                1,
                                &self.link_pool[(link_id - 1) as usize],
                            );
                        }
                    } else {
                        self.flush(false);
                    }
                } else if !self.runs.is_empty() {
                    self.generated(CowStr::Borrowed(" "), self.style());
                }
            }
            Event::HardBreak => self.flush(true),
            Event::Rule => {
                self.gap();
                let count = self.width.min(60);
                self.generated(CowStr::Borrowed(&DASHES[..count * 3]), MUTED);
                self.run(CowStr::Borrowed("\n"), MUTED, true, range.start, false);
            }
            Event::TaskListMarker(checked) => {
                self.generated(CowStr::Borrowed(if checked { "☑ " } else { "☐ " }), ACCENT)
            }
            Event::FootnoteReference(label) => self.generated(format!("[{label}]"), ACCENT),
            Event::InlineMath(text) | Event::DisplayMath(text) => {
                self.run(text, CODE, false, range.start, false)
            }
        }
    }
}

#[cfg(test)]
mod theme_tests {
    #[test]
    fn embedded_theme_is_identical_to_the_original_default() {
        let themes = syntect::highlighting::ThemeSet::load_defaults();
        assert_eq!(super::syntax_theme(), &themes.themes["base16-ocean.dark"]);
    }
}

impl Iterator for Renderer<'_> {
    type Item = Line;

    fn next(&mut self) -> Option<Line> {
        loop {
            if let Some(line) = self.ready.pop_front() {
                return Some(line);
            }
            if !self.runs.is_empty() {
                self.advance();
                continue;
            }
            if !self.link_pool.is_empty() && self.links.is_empty() {
                self.link_pool.clear();
            }
            if self.code_input.is_some() {
                self.code_line();
                continue;
            }
            if self.finished {
                return None;
            }
            if let Some((event, range)) = self.parser.next() {
                self.event(event, range);
            } else {
                self.flush(false);
                self.finished = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::printable_prefix;

    #[test]
    fn printable_scanner_matches_scalar_at_every_lane_and_byte() {
        for minimum in *b" !" {
            for length in 0..40 {
                for offset in 0..length {
                    for byte in 0..=255 {
                        let mut bytes = vec![b'x'; length];
                        bytes[offset] = byte;
                        let expected = bytes
                            .iter()
                            .take_while(|&&b| b >= minimum && b <= b'~')
                            .count();
                        assert_eq!(
                            printable_prefix(&bytes, minimum),
                            expected,
                            "len={length} offset={offset} byte={byte}"
                        );
                    }
                }
                let spaces = vec![b' '; length];
                assert_eq!(
                    printable_prefix(&spaces, minimum),
                    if minimum == b' ' { length } else { 0 }
                );
            }
        }
    }
}
