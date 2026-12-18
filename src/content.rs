//! The interface between book formats and the reader.

use paperust_doc::SourcePos;

use crate::measure::TextMeasure;
use crate::page::Page;

/// A chapter of a book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// The page on which the chapter starts, counted from the start of the book.
    pub page: u32,
    /// Where the chapter starts in the source: the position of its first word or picture, which
    /// finds its page in any layout ([`crate::Placed`]).
    pub pos: SourcePos,
    /// The chapter title; empty if the book gives none.
    pub title: String,
}

/// Most chapters kept for one book. Further chapters are not listed; a file with more headers
/// than this is not a book with a usable table of contents.
pub const MAX_SECTIONS: usize = 1000;

/// Longest chapter title kept, in bytes.
pub const MAX_SECTION_TITLE_BYTES: usize = 120;

impl Section {
    /// Adds a word to the title, separated by a space, up to [`MAX_SECTION_TITLE_BYTES`].
    pub fn push_title_word(&mut self, word: &[u8]) {
        push_title_word(&mut self.title, word);
    }
}

/// Adds a word to a chapter title, separated by a space, up to [`MAX_SECTION_TITLE_BYTES`]; a
/// word that does not fit is left out.
pub(crate) fn push_title_word(title: &mut String, word: &[u8]) {
    let word = String::from_utf8_lossy(word);
    let separator = usize::from(!title.is_empty());
    if title.len() + separator + word.len() <= MAX_SECTION_TITLE_BYTES {
        if separator == 1 {
            title.push(' ');
        }
        title.push_str(&word);
    }
}

/// A parser that turns a book into pages, a batch at a time.
pub trait ContentParser {
    /// Parses up to `max_pages` pages (0 means no limit) and hands each to `on_page`.
    ///
    /// Returns false if the book cannot be read or `should_abort` stopped the work. After a
    /// successful call [`ContentParser::has_more_content`] tells whether to call again.
    fn parse_pages(
        &mut self,
        measure: &dyn TextMeasure,
        on_page: &mut dyn FnMut(Page),
        max_pages: u32,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> bool;

    /// True while the book has content that is not on an emitted page yet.
    fn has_more_content(&self) -> bool;

    /// Bytes of the source consumed so far and its size, for progress estimates.
    fn progress(&self) -> (u64, u64);

    /// The chapters seen so far, in the order of the book. Pages count from the start of the
    /// book, whatever batch produced them. Empty for formats without chapters.
    fn sections(&self) -> &[Section] {
        &[]
    }
}
