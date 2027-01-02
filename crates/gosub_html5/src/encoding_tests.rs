use super::*;
use crate::document::document_impl::DocumentImpl;
use crate::testing::FIXTURE_ROOT;
use gosub_css3::system::Css3System;
use gosub_interface::config::ModuleConfiguration;
use test_case::test_case;

#[derive(Clone, Debug, PartialEq)]
struct Config;

impl ModuleConfiguration for Config {
    type CssSystem = Css3System;
    type Document = DocumentImpl<Self>;
    type HtmlParser = Html5Parser<'static, Self>;
}

/// Parses `bytes` the way the engine does, and returns the encoding it ends in and the tree.
fn parse(bytes: &[u8]) -> (Encoding, String) {
    let (encoding, confidence) = document_encoding::<Config>(bytes, None, true);
    let mut stream = ByteStream::new(encoding, None);
    stream.read_from_bytes(bytes).unwrap();
    stream.set_confidence(confidence);
    let mut document = DocumentBuilderImpl::new_document::<Config>(None);
    Html5Parser::<Config>::parse_document(&mut stream, &mut document, None).unwrap();
    (stream.encoding(), format!("{document}"))
}

/// The `(data, encoding)` pairs of an html5lib encoding fixture.
fn read_fixture(filename: &str) -> Vec<(Vec<u8>, String)> {
    const DATA: &[u8] = b"#data\n";
    const ENCODING: &[u8] = b"\n#encoding\n";

    let bytes = std::fs::read(format!("{FIXTURE_ROOT}/encoding/{filename}")).unwrap();
    let find = |from: usize, needle: &[u8]| {
        bytes[from..]
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|at| from + at)
    };

    let mut tests = Vec::new();
    let mut pos = 0;
    while let Some(data) = find(pos, DATA).map(|at| at + DATA.len()) {
        let end = find(data, ENCODING).expect("a test without an encoding");
        let label = end + ENCODING.len();
        pos = find(label, b"\n").unwrap_or(bytes.len());
        let label = String::from_utf8(bytes[label..pos].to_vec()).unwrap();
        tests.push((bytes[data..end].to_vec(), label));
    }
    tests
}

// encoding/scripted/tests1.dat is left out: its script writes the declaration, which takes
// `document.write`.
#[test_case("tests1.dat", 59)]
#[test_case("tests2.dat", 22)]
#[test_case("test-yahoo-jp.dat", 1)]
fn html5lib_encoding(filename: &str, count: usize) {
    let tests = read_fixture(filename);
    assert_eq!(tests.len(), count);

    let failed: Vec<String> = tests
        .iter()
        .enumerate()
        .filter_map(|(i, (data, label))| {
            let expected = Encoding::for_label(label).expect("a known label");
            let (encoding, _) = parse(data);
            (encoding != expected).then(|| {
                let data = String::from_utf8_lossy(data);
                format!("#{}: {} instead of {label}\n{data}", i + 1, encoding.name())
            })
        })
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
}

#[test_case(b"<meta charset=windows-1252><p>\x93caf\xe9\x94 \x80 5", "\u{201C}caf\u{E9}\u{201D} \u{20AC} 5"; "windows-1252")]
#[test_case(b"<meta charset=iso-8859-1><p>\x93caf\xe9\x94 \x80 5", "\u{201C}caf\u{E9}\u{201D} \u{20AC} 5"; "iso-8859-1")]
#[test_case(b"<meta charset=us-ascii><p>\x93caf\xe9\x94 \x80 5", "\u{201C}caf\u{E9}\u{201D} \u{20AC} 5"; "us-ascii")]
#[test_case(b"<meta charset=x-user-defined><p>\x80", "\u{20AC}"; "x-user-defined")]
#[test_case(b"<meta charset=iso-8859-2><p>\xb1\xe6\xea", "\u{105}\u{107}\u{119}"; "iso-8859-2")]
#[test_case(b"<meta charset=koi8-r><p>\xd0\xd2\xc9", "\u{43F}\u{440}\u{438}"; "koi8-r")]
#[test_case(b"<meta charset=shift_jis><p>\x93\xfa\x96\x7b", "\u{65E5}\u{672C}"; "shift_jis")]
#[test_case(b"<meta charset=euc-jp><p>\xc6\xfc\xcb\xdc", "\u{65E5}\u{672C}"; "euc-jp")]
#[test_case(b"<meta charset=iso-2022-jp><p>\x1b$BF|K\\\x1b(B", "\u{65E5}\u{672C}"; "iso-2022-jp")]
#[test_case(b"<meta charset=gb2312><p>\xd6\xd0\xce\xc4", "\u{4E2D}\u{6587}"; "gb2312")]
#[test_case(b"<meta charset=big5><p>\xa4\xa4\xa4\xe5", "\u{4E2D}\u{6587}"; "big5")]
#[test_case(b"<meta charset=euc-kr><p>\xc7\xd1\xb1\xdb", "\u{D55C}\u{AE00}"; "euc-kr")]
#[test_case(b"<meta charset=utf-16><p>\xc3\xa9", "\u{E9}"; "utf-16 is utf-8")]
#[test_case(b"<meta charset=utf-8><p>\xc3\xa9", "\u{E9}"; "utf-8")]
#[test_case(b"<p>\x93caf\xe9\x94 \x80 5", "\u{201C}caf\u{E9}\u{201D} \u{20AC} 5"; "undeclared windows-1252")]
#[test_case(b"<p>caf\xc3\xa9", "caf\u{E9}"; "undeclared utf-8")]
#[test_case(b"\xef\xbb\xbf<meta charset=windows-1252><p>\xc3\xa9", "\u{E9}"; "byte order mark")]
fn text_is_decoded(bytes: &[u8], text: &str) {
    let (_, tree) = parse(bytes);
    assert!(tree.contains(text), "{text} not in {tree}");
}

/// A page that is taken for UTF-8, until `meta` after the prescan declares iso-8859-2. Its title
/// and its text are the same two bytes.
fn parse_late_declaration(meta: &str) -> (Encoding, String) {
    let html = format!(
        "<title>\u{E9}</title><!--{}-->{meta}<p>\u{E9}</p>",
        "x".repeat(2 * PRESCAN_BYTES)
    );
    assert_eq!(sniff_encoding(html.as_bytes(), None).0, Encoding::UTF8);
    parse(html.as_bytes())
}

/// A declaration after text that was decoded in another encoding starts the parse again, so
/// that text is right as well. Only the value of an attribute can have character references, so
/// `charset` in a `content` may not be there as such.
#[test_case("<meta charset=iso-8859-2>"; "charset")]
#[test_case("<meta http-equiv=content-type content='text/html; charset=iso-8859-2'>"; "content")]
#[test_case("<meta http-equiv=content-type content='char&#115;et=iso-8859-2'>"; "character reference")]
fn a_late_declaration_changes_the_text_before_it(meta: &str) {
    let (encoding, tree) = parse_late_declaration(meta);
    assert_eq!(encoding, Encoding::for_label("iso-8859-2").unwrap());
    assert_eq!(tree.matches("\u{102}\u{160}").count(), 2, "{tree}");
    assert!(!tree.contains('\u{E9}'), "{tree}");
}

/// The replacement encoding reads no byte as it is, so an ASCII page changes as well.
#[test]
fn a_late_declaration_of_the_replacement_encoding() {
    let html = format!(
        "<title>before</title><!--{}--><meta charset=iso-2022-cn><p>after</p>",
        "x".repeat(2 * PRESCAN_BYTES)
    );
    let (_, tree) = parse(html.as_bytes());
    assert!(tree.contains('\u{FFFD}'), "{tree}");
    assert!(!tree.contains("before") && !tree.contains("after"), "{tree}");
}

/// What only looks like a declaration, past the prescan, does not count.
#[test_case("<!-- <meta charset=iso-8859-2> -->"; "comment")]
#[test_case("<script>'<meta charset=iso-8859-2>'</script>"; "script")]
#[test_case("<noscript><meta charset=iso-8859-2></noscript>"; "noscript")]
fn a_late_declaration_the_parser_does_not_see(markup: &str) {
    let html = format!("<title>é</title><!--{}-->{markup}<p>é", "x".repeat(2 * PRESCAN_BYTES));
    let (encoding, _) = parse(html.as_bytes());
    assert_eq!(encoding, Encoding::UTF8);
}

/// The encoding of the response beats the document's own, and a byte order mark beats both.
#[test]
fn the_transport_encoding_is_certain() {
    let koi8 = Encoding::for_label("koi8-r");
    let sniff = |bytes: &[u8]| document_encoding::<Config>(bytes, koi8, true);

    assert_eq!(
        sniff(b"<title>\xc3\xa9</title><meta charset=utf-8>"),
        (koi8.unwrap(), Confidence::Certain)
    );
    assert_eq!(sniff(b"\xef\xbb\xbf<p>"), (Encoding::UTF8, Confidence::Certain));
}

#[test]
fn utf8_after_a_long_ascii_start_is_found() {
    let html = format!("<!--{}--><p>é", "x".repeat(100 * 1024));
    assert_eq!(sniff_encoding(html.as_bytes(), None).0, Encoding::UTF8);
}

#[test]
fn utf8_cut_off_in_a_character_is_still_utf8() {
    assert_eq!(sniff_encoding(b"<p>\xc3\xa9\xc3", None).0, Encoding::UTF8);
}

#[test_case("text/html; charset=utf-8", Some("UTF-8"); "plain")]
#[test_case("text/html; CharSet = 'koi8-r' x", Some("KOI8-R"); "quoted")]
#[test_case("charset charset=\"koi8-r\"", Some("KOI8-R"); "second match")]
#[test_case("text/html;charset=koi8-r;x", Some("KOI8-R"); "semicolon")]
#[test_case("charset='koi8-r", None; "unmatched quote")]
#[test_case("charset=", None; "no value")]
#[test_case("charset", None; "no equals sign")]
#[test_case("é charset=nope", None; "unknown label")]
fn encoding_in_content(content: &str, expected: Option<&str>) {
    assert_eq!(encoding_from_content(content).map(Encoding::name), expected);
}

#[test_case(b"<?xml version='1.0' encoding='koi8-r'?><p>", Some("KOI8-R"); "xml declaration")]
#[test_case(b"<?xml encoding = \"utf-16\"?>", Some("UTF-8"); "xml utf-16")]
#[test_case(b"<?xml encoding='koi8-r'?><meta charset=euc-jp>", Some("EUC-JP"); "meta before xml declaration")]
#[test_case(b"<?xml version='1.0'?>encoding='koi8-r'", None; "outside the xml declaration")]
#[test_case(b"<\0?\0x\0m\0l\0", Some("UTF-16LE"); "utf-16le xml")]
#[test_case(b"\0<\0?\0x\0m\0l", Some("UTF-16BE"); "utf-16be xml")]
#[test_case(b"<!--><meta charset=koi8-r>", Some("KOI8-R"); "shortest comment")]
#[test_case(b"<!-- <meta charset=koi8-r> -->", None; "in a comment")]
#[test_case(b"<a b='<meta charset=koi8-r>'>", None; "in an attribute")]
#[test_case(b"<meta charset=nope><meta charset=koi8-r>", Some("KOI8-R"); "unknown label first")]
#[test_case(b"<meta charset=nope charset=koi8-r>", None; "repeated attribute")]
#[test_case(b"<meta content='charset=koi8-r'>", None; "content without pragma")]
#[test_case(b"<meta content='charset=koi8-r' http-equiv=Content-Type>", Some("KOI8-R"); "pragma last")]
#[test_case(b"<meta/charset=koi8-r/>", None; "slash in the label")]
#[test_case(b"<META CHARSET = 'KOI8-R' >", Some("KOI8-R"); "uppercase and spaces")]
#[test_case(b"<meta charset=koi8-r", None; "cut off")]
fn prescan_finds(bytes: &[u8], expected: Option<&str>) {
    assert_eq!(prescan(bytes).map(Encoding::name), expected);
}
