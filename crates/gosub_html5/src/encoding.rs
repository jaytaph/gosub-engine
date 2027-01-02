//! Finds the character encoding of a document (WHATWG HTML 13.2.3.2).

use crate::document::builder::DocumentBuilderImpl;
use crate::parser::Html5Parser;
use gosub_interface::config::HasDocument;
use gosub_shared::byte_stream::{ByteStream, Confidence, Encoding};

/// How much of a document the prescan looks at. A declaration has to be within these bytes to
/// be valid; the parser still sees the ones after it.
const PRESCAN_BYTES: usize = 1024;

/// The encoding to parse `bytes` in, and how sure it is. `transport` is the one the response
/// named, if it named any; only a byte order mark beats it.
///
/// The parser may find another declaration than the prescan does, or one the prescan does not
/// reach. Text that was decoded by then is wrong, and the parse has to restart (13.2.3.4). The
/// scripts of a page cannot run twice, so that first parse is done here, without them, up to the
/// declaration, and only for a document that can need it.
#[must_use]
pub fn document_encoding<C: HasDocument>(
    bytes: &[u8],
    transport: Option<Encoding>,
    scripting_enabled: bool,
) -> (Encoding, Confidence) {
    // Most documents declare their encoding in here, which saves decoding the rest twice.
    const START: usize = 4 * 1024;

    let (encoding, confidence) = sniff_encoding(bytes, transport);
    if confidence != Confidence::Tentative
        || matches!(encoding, Encoding::UTF16LE | Encoding::UTF16BE)
        || !may_declare_encoding(bytes)
    {
        return (encoding, confidence);
    }

    for len in [START, bytes.len()] {
        let mut stream = ByteStream::new(encoding, None);
        if stream.read_from_bytes(&bytes[..len.min(bytes.len())]).is_err() {
            break;
        }
        let mut document = DocumentBuilderImpl::new_document::<C>(None);
        Html5Parser::<C>::parse_until_encoding(&mut stream, &mut document, scripting_enabled);
        if stream.confidence() == Confidence::Certain {
            return (stream.encoding(), Confidence::Certain);
        }
    }
    (encoding, confidence)
}

/// The encoding sniffing algorithm: a byte order mark or else `transport`, which are certain, else
/// what the prescan finds, else a guess.
#[must_use]
pub fn sniff_encoding(bytes: &[u8], transport: Option<Encoding>) -> (Encoding, Confidence) {
    if let Some(encoding) = Encoding::from_bom(bytes).or(transport) {
        return (encoding, Confidence::Certain);
    }
    let encoding = prescan(&bytes[..bytes.len().min(PRESCAN_BYTES)]).unwrap_or_else(|| Encoding::guess(bytes));
    (encoding, Confidence::Tentative)
}

/// Whether `bytes` have something that may be a `<meta>` with a declaration. It looks for the names
/// of the attributes: a value may be written with character references, a name may not.
fn may_declare_encoding(bytes: &[u8]) -> bool {
    find_ignore_case(bytes, b"<meta").is_some_and(|at| {
        let rest = &bytes[at..];
        find_ignore_case(rest, b"charset").is_some() || find_ignore_case(rest, b"http-equiv").is_some()
    })
}

/// Where the first `needle` in `bytes` starts, in any ASCII case
fn find_ignore_case(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    bytes.windows(needle.len()).position(|w| w.eq_ignore_ascii_case(needle))
}

/// Extracts a character encoding from the `content` of a `<meta>` (WHATWG HTML 2.5.3).
pub(crate) fn encoding_from_content(content: &str) -> Option<Encoding> {
    const CHARSET: &[u8] = b"charset";
    let is_space = |c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ');

    let mut rest = content;
    loop {
        let at = find_ignore_case(rest.as_bytes(), CHARSET)?;
        rest = rest[at + CHARSET.len()..].trim_start_matches(is_space);
        if let Some(value) = rest.strip_prefix('=') {
            rest = value.trim_start_matches(is_space);
            break;
        }
    }

    let label = match rest.chars().next()? {
        quote @ ('"' | '\'') => rest[1..].split_once(quote)?.0,
        _ => rest.split(|c| is_space(c) || c == ';').next()?,
    };
    Encoding::for_label(label)
}

/// Prescans `bytes` for a declared encoding.
fn prescan(bytes: &[u8]) -> Option<Encoding> {
    if bytes.starts_with(b"<\0?\0x\0") {
        return Some(Encoding::UTF16LE);
    }
    if bytes.starts_with(b"\0<\0?\0x") {
        return Some(Encoding::UTF16BE);
    }
    Prescan { bytes, pos: 0 }
        .run()
        .or_else(|| xml_encoding(bytes))
        .map(Encoding::declared_in_markup)
}

/// The encoding an XML declaration at the start of `bytes` names.
fn xml_encoding(bytes: &[u8]) -> Option<Encoding> {
    const ENCODING: &[u8] = b"encoding";
    let skip_space = |b: &[u8]| b.iter().position(|&b| b > 0x20);

    if !bytes.starts_with(b"<?xml") {
        return None;
    }
    let end = bytes.iter().position(|&b| b == b'>')?;
    let at = bytes[..end].windows(ENCODING.len()).position(|w| w == ENCODING)?;
    let rest = &bytes[at + ENCODING.len()..];
    let rest = rest[skip_space(rest)?..].strip_prefix(b"=")?;
    let (quote, rest) = rest[skip_space(rest)?..].split_first()?;
    if !matches!(quote, b'"' | b'\'') {
        return None;
    }
    let label = &rest[..rest.iter().position(|b| b == quote)?];
    if label.iter().any(|&b| b <= 0x20) {
        return None;
    }
    Encoding::for_label(std::str::from_utf8(label).ok()?)
}

/// The prescan of a byte stream. Its methods give `None` when they run out of bytes, which ends
/// the scan.
struct Prescan<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Prescan<'_> {
    fn run(&mut self) -> Option<Encoding> {
        loop {
            let rest = self.bytes.get(self.pos..).filter(|rest| !rest.is_empty())?;
            if rest.starts_with(b"<!--") {
                // The dashes of `<!--` can be those of `-->` as well.
                self.pos += 2;
                self.pos += self.bytes[self.pos..].windows(3).position(|w| w == b"-->")? + 2;
            } else if is_meta(rest) {
                self.pos += b"<meta".len();
                if let Some(encoding) = self.meta()? {
                    return Some(encoding);
                }
            } else if is_tag(rest) {
                self.skip_to(|b| is_space(b) || b == b'>')?;
                while self.attribute()?.is_some() {}
            } else if matches!(rest, [b'<', b'!' | b'/' | b'?', ..]) {
                self.skip_to(|b| b == b'>')?;
            }
            self.pos += 1;
        }
    }

    /// Reads the attributes of a `<meta>`: `Some(None)` when it declares no encoding.
    fn meta(&mut self) -> Option<Option<Encoding>> {
        let mut seen: Vec<Vec<u8>> = Vec::new();
        let mut got_pragma = false;
        let mut need_pragma = None;
        // The outer `None` is "not set", the inner one a label that names no encoding.
        let mut charset: Option<Option<Encoding>> = None;

        while let Some((name, value)) = self.attribute()? {
            if seen.contains(&name) {
                continue;
            }
            let value = String::from_utf8_lossy(&value);
            match name.as_slice() {
                b"http-equiv" => got_pragma |= value == "content-type",
                b"content" if charset.is_none() => {
                    if let Some(encoding) = encoding_from_content(&value) {
                        charset = Some(Some(encoding));
                        need_pragma = Some(true);
                    }
                }
                b"charset" => {
                    charset = Some(Encoding::for_label(&value));
                    need_pragma = Some(false);
                }
                _ => {}
            }
            seen.push(name);
        }

        Some(match need_pragma {
            None => None,
            Some(true) if !got_pragma => None,
            Some(_) => charset.flatten(),
        })
    }

    /// Gets an attribute, as its name and value in lowercase: `Some(None)` at the end of the tag.
    #[allow(clippy::type_complexity)]
    fn attribute(&mut self) -> Option<Option<(Vec<u8>, Vec<u8>)>> {
        self.skip_to(|b| !is_space(b) && b != b'/')?;
        if self.peek()? == b'>' {
            return Some(None);
        }

        let mut name = Vec::new();
        loop {
            match self.peek()? {
                b'=' if !name.is_empty() => break,
                b if is_space(b) => {
                    self.skip_to(|b| !is_space(b))?;
                    if self.peek()? != b'=' {
                        return Some(Some((name, Vec::new())));
                    }
                    break;
                }
                b'/' | b'>' => return Some(Some((name, Vec::new()))),
                b => name.push(b.to_ascii_lowercase()),
            }
            self.pos += 1;
        }

        // Past the `=`.
        self.pos += 1;
        self.skip_to(|b| !is_space(b))?;
        let start = self.pos;
        let value = match self.peek()? {
            quote @ (b'"' | b'\'') => {
                self.pos += 1;
                self.skip_to(|b| b == quote)?;
                self.pos += 1;
                &self.bytes[start + 1..self.pos - 1]
            }
            _ => {
                self.skip_to(|b| is_space(b) || b == b'>')?;
                &self.bytes[start..self.pos]
            }
        };
        Some(Some((name, value.to_ascii_lowercase())))
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Moves to the first byte from here on that `found` accepts.
    fn skip_to(&mut self, found: impl Fn(u8) -> bool) -> Option<()> {
        self.pos += self.bytes.get(self.pos..)?.iter().position(|&b| found(b))?;
        Some(())
    }
}

/// `<meta`, followed by a space or a slash
fn is_meta(bytes: &[u8]) -> bool {
    bytes.len() > 5 && bytes[..5].eq_ignore_ascii_case(b"<meta") && (is_space(bytes[5]) || bytes[5] == b'/')
}

/// The start of a start or end tag
fn is_tag(bytes: &[u8]) -> bool {
    match bytes {
        [b'<', b'/', b, ..] | [b'<', b, ..] => b.is_ascii_alphabetic(),
        _ => false,
    }
}

const fn is_space(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\x0C' | b'\r' | b' ')
}

#[cfg(test)]
#[path = "encoding_tests.rs"]
mod tests;
