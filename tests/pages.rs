//! Compares pagination with the C++ firmware.
//!
//! `testdata/golden/pages/*.txt` of paperust-formats are dumps of the `reader-test` tool of the
//! C++ project for the books in `testdata/books`, frozen as snapshots. The tool measured words by
//! glyph advances, so the test uses the same width mode.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::OnceLock;

use paperust_fonts::{EpdFont, FontFamily, Style};
use paperust_layout::{BlockStyle, ContentParser, FontMeasure, Page, PlainTextParser, RenderConfig, WidthMode};
use paperust_text::Codepoints;

fn testdata(path: &str) -> PathBuf {
    PathBuf::from(concat!(env!("PAPERUST_FORMATS_DIR"), "/testdata")).join(path)
}

/// The reader font of the tests: Roboto with 2 bits per pixel at the small reader size of the
/// Paperust firmware, with bold and italic (bold stands in for bold-italic). The faces are copies
/// in `testdata/fonts/`; the layout and the goldens depend on their metrics.
fn reader_family() -> &'static FontFamily<'static> {
    static FAMILY: OnceLock<FontFamily<'static>> = OnceLock::new();
    FAMILY.get_or_init(|| {
        let face = |bytes: &'static [u8]| EpdFont::parse(bytes).expect("test font");
        let bold =
            face(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/fonts/reader_small_bold.epdfont")));
        FontFamily {
            regular: face(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/fonts/reader_small.epdfont"))),
            italic: Some(face(include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/fonts/reader_small_italic.epdfont"
            )))),
            bold_italic: Some(bold.clone()),
            bold: Some(bold),
        }
    })
}

/// The identifier of that font in the firmware; the layout records it in the cache key only.
const READER_SMALL: i32 = -1_039_698_260;

/// The configuration `reader-test` uses: the X4 portrait viewport with a status bar.
fn config() -> RenderConfig {
    RenderConfig {
        font_id: READER_SMALL,
        line_compression: 1.0,
        indent_level: 0,
        spacing_level: 1,
        paragraph_alignment: BlockStyle::Justified,
        hyphenation: true,
        plain_text_hyphenation: false,
        show_images: false,
        viewport_width: 464,
        viewport_height: 765,
    }
}

/// Formats pages like `dumpPages` of `reader-test`: every word followed by a space, characters
/// without a glyph as `?`.
fn dump(pages: &[Page], family: &FontFamily) -> String {
    let mut out = String::new();
    for (index, page) in pages.iter().enumerate() {
        writeln!(out, "    --- Page {index} ---").unwrap();
        for (line, ..) in page.lines() {
            for word in &line.words {
                for cp in Codepoints::new(&word.text) {
                    let shown = if family.glyph(cp, Style::Regular).is_some() { char::from_u32(cp) } else { None };
                    out.push(shown.unwrap_or('?'));
                }
                out.push(' ');
            }
            out.push('\n');
        }
    }
    out
}

/// The page lines of a golden dump, without the header and summary lines of the tool.
fn golden_pages(name: &str, prefix: &str) -> String {
    let path = testdata("golden/pages").join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    text.lines().filter(|line| !line.starts_with(prefix)).fold(String::new(), |mut out, line| {
        out.push_str(line);
        out.push('\n');
        out
    })
}

/// Parses a text file in batches as the page cache does: five pages at a time, fifty once the
/// cache holds thirty pages.
fn paginate_txt(path: PathBuf, first_batch: u32) -> Vec<Page> {
    paginate_txt_with(path, first_batch, config())
}

fn paginate_txt_with(path: PathBuf, first_batch: u32, config: RenderConfig) -> Vec<Page> {
    let family = reader_family();
    let measure = FontMeasure::new(family, WidthMode::AdvanceSum);
    let mut parser = PlainTextParser::new(path, config);
    let mut pages = Vec::new();
    let mut batch = first_batch;
    while parser.has_more_content() {
        let before = pages.len();
        let ok = parser.parse_pages(&measure, &mut |page| pages.push(page), batch, &mut || false);
        assert!(ok, "parse failed after {} pages", pages.len());
        assert!(pages.len() > before || !parser.has_more_content(), "no progress after {} pages", pages.len());
        if batch != 0 {
            batch = if pages.len() >= 30 { 50 } else { 5 };
        }
    }
    pages
}

fn assert_same(actual: &str, expected: &str) {
    let mismatch = actual.lines().zip(expected.lines()).enumerate().find(|(_, (a, e))| a != e);
    if let Some((line, (ours, theirs))) = mismatch {
        panic!("line {} differs\n  rust: {ours:?}\n  c++:  {theirs:?}", line + 1);
    }
    assert_eq!(actual.lines().count(), expected.lines().count(), "number of lines");
}

#[test]
fn txt_pages_match_cpp() {
    let pages = paginate_txt(testdata("books/reference.txt"), 5);
    assert_same(&dump(&pages, reader_family()), &golden_pages("reference.txt.txt", "TXT:"));
}

#[test]
fn batch_size_does_not_change_pages() {
    let batched = paginate_txt(testdata("books/reference.txt"), 5);
    let unlimited = paginate_txt(testdata("books/reference.txt"), 0);
    let single = paginate_txt(testdata("books/reference.txt"), 1);
    assert_eq!(batched.len(), unlimited.len());
    assert_eq!(batched, unlimited);
    assert_eq!(dump(&single, reader_family()), dump(&unlimited, reader_family()));
}

#[test]
fn detected_language_hyphenates_without_adding_pages() {
    let hyphenated = RenderConfig { plain_text_hyphenation: true, ..config() };
    let plain = paginate_txt(testdata("books/reference.txt"), 0);
    let with_patterns = paginate_txt_with(testdata("books/reference.txt"), 0, hyphenated.clone());
    assert!(with_patterns.len() <= plain.len(), "{} pages with patterns, {} without", with_patterns.len(), plain.len());
    let (plain, with_patterns) = (dump(&plain, reader_family()), dump(&with_patterns, reader_family()));
    assert_ne!(plain, with_patterns, "English patterns must change some line breaks");

    let single = paginate_txt_with(testdata("books/reference.txt"), 1, hyphenated);
    assert_eq!(dump(&single, reader_family()), with_patterns, "the batch size must not matter");
}
