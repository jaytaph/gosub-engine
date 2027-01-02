//! The WHATWG HTML spec as benchmark input, for the `html_parser` and `tokenizer` benchmarks.

use std::io::Read as _;

/// How many bytes of the WHATWG spec to feed the parser in the `whatwg_spec`
/// (slice) benchmarks. The slice gives fast, stable samples; the `whatwg_full`
/// benchmark parses the entire ~15.5 MB file to expose scaling behavior.
const WHATWG_BENCH_BYTES: usize = 512 * 1024;

/// Loads the full WHATWG HTML Living Standard from `resources/whatwg.html.gz`
/// in the workspace root. Decompressed once at startup.
pub fn load_whatwg_spec_full() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/whatwg.html.gz");
    let file = std::fs::File::open(&path).unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()));
    let mut decoder = flate2::read::GzDecoder::new(file);
    let mut html = String::new();
    decoder
        .read_to_string(&mut html)
        .expect("failed to decompress whatwg.html.gz");

    // Neuter external resource URLs: the parser fetches stylesheets synchronously
    // during parsing, and a CPU benchmark must not depend on the network.
    #[allow(clippy::disallowed_methods)] // str::replace: one-time setup, not a hot path
    html.replace("https://resources.whatwg.org/", "bench://resources.whatwg.org/")
}

/// Returns the first `WHATWG_BENCH_BYTES` of the spec, truncated at the last
/// `>` before the byte limit so we never cut inside a tag.
pub fn whatwg_slice(full: &str) -> String {
    if full.len() <= WHATWG_BENCH_BYTES {
        return full.to_string();
    }
    let cut = full[..WHATWG_BENCH_BYTES]
        .rfind('>')
        .map(|i| i + 1)
        .unwrap_or(WHATWG_BENCH_BYTES);
    full[..cut].to_string()
}
