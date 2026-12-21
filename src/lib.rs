//! Text layout: from words to lines to pages.
//!
//! [`ParsedText`] collects the words of a paragraph and breaks them into lines of a given width,
//! hyphenating and justifying as it goes. The [`Paginator`] feeds it from the document events of
//! `paperust-doc` and stacks the lines into [`Page`]s; the format parsers that do not emit events
//! yet feed it themselves. Page numbers depend on these algorithms pixel for pixel: a change
//! that moves a line changes [`LAYOUT_VERSION`].

mod config;
mod content;
mod measure;
mod page;
mod paginator;
mod parsed_text;

pub use config::{HEADING_SIZES, LAYOUT_VERSION, LayoutSettings, Typesetting, heading_size, line_height_scale};
pub use content::{ContentParser, MAX_SECTION_TITLE_BYTES, MAX_SECTIONS, Section};
pub use measure::{FontMeasure, MAX_SIZES, SMALL_CAPS_PERCENT, TextMeasure};
pub use page::{BlockStyle, LineWord, LinkTarget, Page, PageCell, PageElement, PageLink, PageNote, TextLine};
pub use paginator::{
    LongBlocks, MAX_NOTES_PER_BATCH, MAX_TABLE_CELLS, MAX_TABLE_COLUMNS, MAX_TABLE_TEXT, MAX_TABLE_WORDS, Paginated,
    Paginator,
};
pub use parsed_text::{Face, LayoutContext, LineInfo, LineMarks, MAX_WORDS_PER_BLOCK, ParsedText};
