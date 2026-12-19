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

pub use config::{LAYOUT_VERSION, LayoutSettings, Typesetting};
pub use content::{ContentParser, MAX_SECTION_TITLE_BYTES, MAX_SECTIONS, Section};
pub use measure::{FontMeasure, TextMeasure};
pub use page::{BlockStyle, LineWord, Page, PageElement, TextLine};
pub use paginator::{LongBlocks, Paginated, Paginator};
pub use parsed_text::{LayoutContext, LineInfo, MAX_WORDS_PER_BLOCK, ParsedText};
