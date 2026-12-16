//! Structural validation and entry-level inspection of Bilibili/Dandanplay
//! danmaku XML sidecars.

use std::{
    fmt,
    io::{self, BufRead, BufReader, Cursor, Read},
    path::Path,
};

use quick_xml::{
    events::{BytesStart, Event},
    reader::Reader,
};

pub const MAX_DANMAKU_XML_BYTES: usize = 50 * 1024 * 1024;
/// Longest accepted danmaku text, counted in Unicode code points.
pub const MAX_DANMAKU_TEXT_CHARS: usize = 200;
pub const MIN_DANMAKU_FONT_SIZE: f64 = 12.0;
pub const MAX_DANMAKU_FONT_SIZE: f64 = 64.0;
pub const MAX_DANMAKU_TIME_SECONDS: f64 = 86_400.0;
pub const MIN_DANMAKU_MODE: f64 = 1.0;
pub const MAX_DANMAKU_MODE: f64 = 6.0;
pub const MAX_DANMAKU_COLOR: f64 = 0x00FF_FFFF as f64;

/// Entry-level outcome of inspecting one danmaku XML document.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DanmakuXmlStats {
    /// Entries the playback parser would render.
    pub valid_entries: usize,
    /// Entries the playback parser would skip.
    pub dropped_entries: usize,
}

impl DanmakuXmlStats {
    pub fn total_entries(&self) -> usize {
        self.valid_entries + self.dropped_entries
    }
}

const STREAM_READER_BUFFER_BYTES: usize = 64 * 1024;

pub fn validate_danmaku_xml(bytes: &[u8]) -> Result<(), DanmakuXmlError> {
    inspect_danmaku_xml(bytes).map(|_| ())
}

/// Validates a danmaku sidecar file by streaming through a bounded 64 KiB buffer without reading
/// the whole file into a `Vec<u8>` or retaining parsed entries in memory.
pub fn validate_danmaku_xml_file(path: &Path) -> Result<(), DanmakuXmlError> {
    let file = std::fs::File::open(path)
        .map_err(|error| DanmakuXmlError::InvalidXml(error.to_string()))?;
    let metadata = file
        .metadata()
        .map_err(|error| DanmakuXmlError::InvalidXml(error.to_string()))?;
    if metadata.len() == 0 {
        return Err(DanmakuXmlError::Empty);
    }
    if metadata.len() > MAX_DANMAKU_XML_BYTES as u64 {
        return Err(DanmakuXmlError::TooLarge);
    }
    let reader = BufReader::with_capacity(STREAM_READER_BUFFER_BYTES, file);
    inspect_danmaku_xml_reader(reader).map(|_| ())
}

/// Validates the document and returns the per-entry counts without retaining a DOM of entries.
pub fn inspect_danmaku_xml(bytes: &[u8]) -> Result<DanmakuXmlStats, DanmakuXmlError> {
    if bytes.is_empty() {
        return Err(DanmakuXmlError::Empty);
    }
    if bytes.len() > MAX_DANMAKU_XML_BYTES {
        return Err(DanmakuXmlError::TooLarge);
    }
    inspect_danmaku_xml_reader(Cursor::new(bytes))
}

/// Streams a danmaku XML reader and returns per-entry validity counts in constant memory.
pub fn inspect_danmaku_xml_reader<R: BufRead>(
    reader: R,
) -> Result<DanmakuXmlStats, DanmakuXmlError> {
    let stats = walk_danmaku_xml(reader, |_| {})?;
    if stats.valid_entries == 0 {
        return Err(DanmakuXmlError::MissingDanmaku);
    }
    Ok(stats)
}

/// One `<d>` entry that passed the shared entry rules.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedDanmakuEntry {
    /// Value of the `p` attribute, ready to be written back (unescaped).
    pub attribute: String,
    /// Decoded, trimmed entry text.
    pub text: String,
    /// True when the entry only stayed valid because a field was corrected.
    pub corrected: bool,
}

/// Result of walking a structurally valid danmaku document.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ParsedDanmakuDocument {
    pub entries: Vec<ParsedDanmakuEntry>,
    pub dropped_entries: usize,
}

impl ParsedDanmakuDocument {
    pub fn total_entries(&self) -> usize {
        self.entries.len() + self.dropped_entries
    }
}

struct BoundedBufReader<R> {
    inner: R,
    max_bytes: usize,
    bytes_read: usize,
    saw_any: bool,
    overflowed: bool,
}

impl<R> BoundedBufReader<R> {
    fn new(inner: R, max_bytes: usize) -> Self {
        Self {
            inner,
            max_bytes,
            bytes_read: 0,
            saw_any: false,
            overflowed: false,
        }
    }
}

impl<R: BufRead> Read for BoundedBufReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let buf = self.fill_buf()?;
        let len = buf.len().min(out.len());
        out[..len].copy_from_slice(&buf[..len]);
        self.consume(len);
        Ok(len)
    }
}

impl<R: BufRead> BufRead for BoundedBufReader<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.overflowed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "danmaku XML exceeds size limit",
            ));
        }
        let buf = self.inner.fill_buf()?;
        if !buf.is_empty() {
            self.saw_any = true;
        }
        let remaining = self.max_bytes.saturating_sub(self.bytes_read);
        if buf.len() > remaining {
            self.overflowed = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "danmaku XML exceeds size limit",
            ));
        }
        Ok(buf)
    }

    fn consume(&mut self, amt: usize) {
        self.bytes_read = self.bytes_read.saturating_add(amt);
        self.inner.consume(amt);
    }
}

/// Structural validation plus entry classification.
pub fn parse_danmaku_document(bytes: &[u8]) -> Result<ParsedDanmakuDocument, DanmakuXmlError> {
    if bytes.is_empty() {
        return Err(DanmakuXmlError::Empty);
    }
    if bytes.len() > MAX_DANMAKU_XML_BYTES {
        return Err(DanmakuXmlError::TooLarge);
    }

    let mut document = ParsedDanmakuDocument::default();
    let stats = walk_danmaku_xml(Cursor::new(bytes), |parsed| {
        document.entries.push(parsed);
    })?;
    document.dropped_entries = stats.dropped_entries;
    Ok(document)
}

fn walk_danmaku_xml<R, F>(input: R, mut on_valid: F) -> Result<DanmakuXmlStats, DanmakuXmlError>
where
    R: BufRead,
    F: FnMut(ParsedDanmakuEntry),
{
    let mut reader = Reader::from_reader(BoundedBufReader::new(input, MAX_DANMAKU_XML_BYTES));
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut depth = 0_usize;
    let mut saw_root = false;
    let mut stats = DanmakuXmlStats::default();
    let mut entry: Option<EntryState> = None;
    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Eof) => break,
            Ok(Event::Start(event)) => {
                let name = local_name(event.name().as_ref()).to_vec();
                if depth == 0 {
                    if saw_root || name != b"i" {
                        return Err(DanmakuXmlError::InvalidRoot);
                    }
                    saw_root = true;
                } else if depth == 1 && name == b"d" {
                    entry = Some(EntryState::new(&event, depth));
                } else if let Some(state) = entry.as_mut() {
                    state.invalid = true;
                }
                depth = depth.saturating_add(1);
            }
            Ok(Event::Empty(event)) => {
                let name = local_name(event.name().as_ref()).to_vec();
                if depth == 0 {
                    if saw_root || name != b"i" {
                        return Err(DanmakuXmlError::InvalidRoot);
                    }
                    saw_root = true;
                } else if depth == 1 && name == b"d" {
                    stats.dropped_entries += 1;
                } else if let Some(state) = entry.as_mut() {
                    state.invalid = true;
                }
            }
            Ok(Event::End(_)) => {
                if depth == 0 {
                    return Err(DanmakuXmlError::InvalidXml(
                        "unexpected closing element".to_owned(),
                    ));
                }
                depth -= 1;
                if entry
                    .as_ref()
                    .is_some_and(|state| state.start_depth == depth)
                    && let Some(state) = entry.take()
                {
                    match state.finish() {
                        Some(parsed) => {
                            stats.valid_entries += 1;
                            on_valid(parsed);
                        }
                        None => stats.dropped_entries += 1,
                    }
                }
            }
            Ok(Event::Text(event)) => {
                if let Some(state) = entry.as_mut() {
                    if depth == state.start_depth + 1 {
                        match event.decode() {
                            Ok(text) => state.text.push_str(text.as_ref()),
                            Err(_) => state.invalid = true,
                        }
                    } else {
                        state.invalid = true;
                    }
                }
            }
            Ok(Event::GeneralRef(event)) => {
                if let Some(state) = entry.as_mut() {
                    if depth == state.start_depth + 1 {
                        match event.decode() {
                            Ok(reference) => state.push_reference(reference.as_ref()),
                            Err(_) => state.invalid = true,
                        }
                    } else {
                        state.invalid = true;
                    }
                }
            }
            Ok(Event::CData(_) | Event::Comment(_) | Event::PI(_) | Event::Decl(_)) => {
                if let Some(state) = entry.as_mut() {
                    state.invalid = true;
                }
            }
            Ok(Event::DocType(_)) => {
                return Err(DanmakuXmlError::InvalidXml(
                    "document type declarations are not allowed".to_owned(),
                ));
            }
            Err(error) => {
                if reader.get_ref().overflowed {
                    return Err(DanmakuXmlError::TooLarge);
                }
                return Err(DanmakuXmlError::InvalidXml(error.to_string()));
            }
        }
        buffer.clear();
    }
    if reader.get_ref().overflowed {
        return Err(DanmakuXmlError::TooLarge);
    }
    if !reader.get_ref().saw_any {
        return Err(DanmakuXmlError::Empty);
    }
    if !saw_root || depth != 0 {
        return Err(DanmakuXmlError::InvalidXml(
            "danmaku XML document is incomplete".to_owned(),
        ));
    }
    Ok(stats)
}

struct EntryState {
    start_depth: usize,
    attribute: Option<String>,
    text: String,
    invalid: bool,
}

impl EntryState {
    fn new(event: &BytesStart<'_>, start_depth: usize) -> Self {
        Self {
            start_depth,
            attribute: danmaku_p_attribute(event),
            text: String::new(),
            invalid: false,
        }
    }

    fn push_reference(&mut self, reference: &str) {
        let lowered = reference.to_ascii_lowercase();
        match lowered.as_str() {
            "lt" => self.text.push('<'),
            "gt" => self.text.push('>'),
            "amp" => self.text.push('&'),
            "quot" => self.text.push('"'),
            "apos" => self.text.push('\''),
            _ => match decode_numeric_reference(&lowered) {
                Some(character) => self.text.push(character),
                None => {
                    self.text.push('&');
                    self.text.push_str(reference);
                    self.text.push(';');
                }
            },
        }
    }

    fn finish(self) -> Option<ParsedDanmakuEntry> {
        if self.invalid {
            return None;
        }
        let attribute = self.attribute?;
        normalize_entry(attribute, &self.text)
    }
}

fn decode_numeric_reference(lowered: &str) -> Option<char> {
    let digits = if let Some(hex) = lowered.strip_prefix("#x") {
        return u32::from_str_radix(hex, 16)
            .ok()
            .filter(|value| *value <= 0x10_FFFF)
            .and_then(char::from_u32);
    } else {
        lowered.strip_prefix('#')?
    };
    let digits: String = digits.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits
        .parse::<u32>()
        .ok()
        .filter(|value| *value <= 0x10_FFFF)
        .and_then(char::from_u32)
}

fn danmaku_p_attribute(event: &BytesStart<'_>) -> Option<String> {
    let attributes = event.attributes();
    for attribute in attributes.flatten() {
        if !attribute
            .key
            .local_name()
            .as_ref()
            .eq_ignore_ascii_case(b"p")
        {
            continue;
        }
        return std::str::from_utf8(attribute.value.as_ref())
            .ok()
            .map(str::to_owned);
    }
    None
}

fn normalize_entry(attribute: String, raw_text: &str) -> Option<ParsedDanmakuEntry> {
    let mut fields: Vec<String> = attribute.split(',').map(str::to_owned).collect();
    if fields.len() < 4 {
        return None;
    }
    let time = parse_danmaku_number(&fields[0])?;
    if !(0.0..=MAX_DANMAKU_TIME_SECONDS).contains(&time) {
        return None;
    }
    let mode = parse_danmaku_number(&fields[1])?;
    if mode.fract() != 0.0 || !(MIN_DANMAKU_MODE..=MAX_DANMAKU_MODE).contains(&mode) {
        return None;
    }
    let mut size = parse_danmaku_number(&fields[2])?;
    let color = parse_danmaku_number(&fields[3])?;
    if color.fract() != 0.0 || !(0.0..=MAX_DANMAKU_COLOR).contains(&color) {
        return None;
    }
    let normalized_text = raw_text.replace("\r\n", "\n").replace('\r', "\n");
    let text = trim_danmaku_text(&normalized_text);
    if text.is_empty()
        || text.chars().count() > MAX_DANMAKU_TEXT_CHARS
        || text.chars().any(is_control_character)
    {
        return None;
    }
    let mut corrected = text != raw_text;
    if !(MIN_DANMAKU_FONT_SIZE..=MAX_DANMAKU_FONT_SIZE).contains(&size) {
        size = size.clamp(MIN_DANMAKU_FONT_SIZE, MAX_DANMAKU_FONT_SIZE);
        fields[2] = format_danmaku_number(size);
        corrected = true;
    }
    Some(ParsedDanmakuEntry {
        attribute: fields.join(","),
        text: text.to_owned(),
        corrected,
    })
}

fn parse_danmaku_number(value: &str) -> Option<f64> {
    let trimmed = value.trim_matches(is_javascript_whitespace);
    if trimmed.is_empty() {
        return Some(0.0);
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u64::from_str_radix(hex, 16)
            .ok()
            .map(|value| value as f64)
            .filter(|value| value.is_finite());
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

fn format_danmaku_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn trim_danmaku_text(value: &str) -> &str {
    value.trim_matches(is_javascript_whitespace)
}

fn is_javascript_whitespace(value: char) -> bool {
    value.is_whitespace() || value == '\u{feff}'
}

fn is_control_character(value: char) -> bool {
    matches!(
        value,
        '\u{0000}'..='\u{0008}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000E}'..='\u{001F}'
            | '\u{007F}'
    )
}

fn local_name(name: &[u8]) -> &[u8] {
    name.rsplit(|value| *value == b':').next().unwrap_or(name)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DanmakuXmlError {
    Empty,
    TooLarge,
    InvalidRoot,
    MissingDanmaku,
    InvalidXml(String),
}

impl fmt::Display for DanmakuXmlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("danmaku XML is empty"),
            Self::TooLarge => formatter.write_str("danmaku XML is too large"),
            Self::InvalidRoot => formatter.write_str("danmaku XML root must be <i>"),
            Self::MissingDanmaku => formatter.write_str("danmaku XML has no valid <d> entries"),
            Self::InvalidXml(message) => write!(formatter, "danmaku XML is invalid: {message}"),
        }
    }
}

impl std::error::Error for DanmakuXmlError {}
