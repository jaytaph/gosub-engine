//! The documents the `tokenizer` and `tokenizer_memory` benchmarks read, so the two describe
//! the same work.

use std::cell::RefCell;
use std::hint::black_box;
use std::rc::Rc;

use gosub_html5::parser::errors::ErrorLogger;
use gosub_html5::tokenizer::state::State;
use gosub_html5::tokenizer::token::Token;
use gosub_html5::tokenizer::{ParserData, Tokenizer};
use gosub_shared::byte_stream::ByteStream;

use crate::whatwg::{load_whatwg_spec_full, whatwg_slice};

/// Size of the generated documents
const GENERATED_BYTES: usize = 512 * 1024;

/// Repeats `part` up to `GENERATED_BYTES`. Without a newline in it, the document is one line.
fn repeated(part: &str) -> String {
    part.repeat(GENERATED_BYTES / part.len())
}

/// Reads every token of the stream and returns how many there were. Switches to the text
/// states the tree builder would pick, so scripts and styles are not read as markup.
pub fn tokenize(stream: &mut ByteStream) -> usize {
    let error_logger = Rc::new(RefCell::new(ErrorLogger::new()));
    let mut tokenizer = Tokenizer::new(stream, None, error_logger);
    let mut count = 0;
    loop {
        let token = tokenizer.next_token(ParserData::default()).unwrap();
        count += 1;
        match &token {
            Token::Eof { .. } => return count,
            Token::StartTag { name, .. } => match name.as_str() {
                "script" => tokenizer.state = State::ScriptData,
                "style" => tokenizer.state = State::RAWTEXT,
                "title" | "textarea" => tokenizer.state = State::RCDATA,
                _ => {}
            },
            _ => {}
        }
        black_box(token);
    }
}

/// Name and HTML of each document. The one-line ones are there for the source locations: a
/// column is counted from the last one on the same line, and counting from the start of the
/// line each time would make them quadratic.
pub fn documents() -> [(&'static str, String); 3] {
    [
        ("whatwg_spec", whatwg_slice(&load_whatwg_spec_full())),
        (
            "one_line_ascii",
            repeated("<li class=\"item\"><a href=\"/x?a=1&amp;b=2\">Some item text</a></li>"),
        ),
        (
            "one_line_unicode",
            repeated("<li class=\"item\"><a href=\"/x\">Gr\u{fc}\u{df}e \u{4e16}\u{754c} \u{1f600}</a></li>"),
        ),
    ]
}
