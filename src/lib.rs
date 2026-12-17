//! Text layout: from words to lines to pages.
//!
//! [`ParsedText`] collects the words of a paragraph and breaks them into lines of a given width,
//! hyphenating and justifying as it goes. Content parsers such as [`PlainTextParser`] feed it
//! and stack the lines into [`Page`]s. The algorithms are ports of the C++ firmware; page
//! numbers depend on them pixel for pixel, so `tests/pages.rs` compares whole books with the
//! C++ output.

mod config;
mod content;
mod encoding;
mod measure;
mod page;
mod paginator;
mod parsed_text;
mod plain_text;

pub use config::{LAYOUT_VERSION, RenderConfig};
pub use content::{ContentParser, MAX_SECTION_TITLE_BYTES, MAX_SECTIONS, Section};
pub use encoding::{Encoding, detect_encoding};
pub use measure::{FontMeasure, TextMeasure};
pub use page::{BlockStyle, LineWord, Page, PageElement, TextLine};
pub use paginator::{Paginated, Paginator};
pub use parsed_text::{LayoutContext, MAX_WORDS_PER_BLOCK, ParsedText};
pub use plain_text::{PlainTextParser, text_hyphenator};
