//! Laid-out content: lines of positioned words and pages of lines.

use std::fmt;
use std::sync::Arc;

use paperust_doc::{Baseline, NoteId, SourcePos};
use paperust_fonts::Style;

/// Alignment of the lines of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockStyle {
    Justified,
    Left,
    Center,
    Right,
}

/// A word and its horizontal position in the line: the left edge of the run it is drawn as.
/// With bidi ([`crate::Typesetting::bidi`]) a word of more than one direction is drawn as
/// several, one per piece of one direction, in the order of the text (their `x` give the order
/// on the line), and `rtl` says that the piece is drawn right to left. A word in small capitals
/// is drawn as several too, one per run of capitals and of lowercase letters made capitals.
#[derive(Clone, PartialEq, Eq)]
pub struct LineWord {
    pub text: Vec<u8>,
    pub x: u16,
    pub style: Style,
    pub rtl: bool,
    /// The size step it is drawn at ([`crate::TextMeasure::size_step`]): 0 the size of the
    /// body text, 1 the next larger size of the font, -1 the next smaller. The words of a line
    /// share a baseline, below the top of the line by the largest ascender among their sizes.
    pub size: i8,
    /// Raised (a superscript) or lowered (a subscript) from the baseline of the line
    /// ([`LineWord::raise`]).
    pub baseline: Baseline,
}

impl LineWord {
    /// A word drawn left to right at the size of the body text.
    pub fn new(text: Vec<u8>, x: u16, style: Style) -> Self {
        Self { text, x, style, rtl: false, size: 0, baseline: Baseline::Normal }
    }

    /// How far a word on `baseline` is drawn above the baseline of the line (below for less
    /// than 0), with `ascender` the ascender of its size: a superscript by half of it, a
    /// subscript down by a quarter. The line keeps its height, so a raised word may reach into
    /// the spacing above it.
    pub fn raise(baseline: Baseline, ascender: i32) -> i32 {
        match baseline {
            Baseline::Normal => 0,
            Baseline::Super => ascender / 2,
            Baseline::Sub => -ascender / 4,
        }
    }
}

impl fmt::Debug for LineWord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // As derived, with `rtl`, `size` and `baseline` shown only when they are set, so that
        // the debug form of the pages without them, which tests hash into digests, is that of
        // before the fields.
        let mut word = f.debug_struct("LineWord");
        word.field("text", &self.text).field("x", &self.x).field("style", &self.style);
        if self.rtl {
            word.field("rtl", &self.rtl);
        }
        if self.size != 0 {
            word.field("size", &self.size);
        }
        if self.baseline != Baseline::Normal {
            word.field("baseline", &self.baseline);
        }
        word.finish()
    }
}

/// One line of text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextLine {
    pub words: Vec<LineWord>,
    pub style: BlockStyle,
}

/// A word of a page that refers to a note ([`paperust_doc::Event::NoteRef`]): the index of its
/// line in [`Page::elements`], of the word in [`TextLine::words`] (of a word drawn in pieces,
/// the last piece), and the note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageNote {
    pub line: u16,
    pub word: u16,
    pub note: NoteId,
}

/// Where a link leads ([`paperust_doc::Link`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LinkTarget {
    /// The element of an id in a file of the book.
    Internal(NoteId),
    /// The start of a file of the book.
    Start(u16),
    /// Out of the book: its URL (or a path the book does not hold), at most
    /// [`paperust_doc::MAX_RUN_BYTES`] bytes.
    External(Arc<str>),
}

/// The words of a page in a link, on one line ([`paperust_doc::Event::LinkStart`]): the index of
/// the line in [`Page::elements`], of its first and last word in [`TextLine::words`] (the pieces
/// drawn), and where the link leads. A link over several lines is one of these per line, in the
/// order of the lines; two links next to each other on a line are two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageLink {
    pub line: u16,
    pub first: u16,
    pub last: u16,
    pub target: LinkTarget,
}

/// The box of a cell of a table on a page ([`paperust_doc::Event::CellStart`]), drawn as a thin
/// frame: its left and top rule at `x` and `y`, its right and bottom rule at `x + width - 1` and
/// `y + height - 1` (the rules of cells next to each other fall on the same pixels). `open_top`:
/// the box goes on a box above it (a cell that a page break or a row of a cell that spans rows
/// cuts), so its top rule is not drawn; `open_bottom`: a box on the same page goes on it, so its
/// bottom rule is not drawn either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageCell {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub open_top: bool,
    pub open_bottom: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageElement {
    Line {
        line: TextLine,
        x: i16,
        y: i16,
    },
    /// A picture converted for the panel: the BMP file at `path`, drawn at its own size.
    Image {
        path: String,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    },
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Page {
    pub elements: Vec<PageElement>,
    /// Where the page starts in the source: the position of its first word, or of its first
    /// picture if a picture comes first. The pieces of a word split by hyphenation have the
    /// position of the word, so a page that starts with the end of a word starts at that word.
    /// A page without words or pictures (an empty last page of an HTML part) starts at the
    /// event that ended it. The starts of the pages of a book never go back. They are positions
    /// of words, which do not depend on the fonts or the settings, so the page that holds a word
    /// is found in any layout as the last page that starts at or before its position (the last
    /// of pages with equal starts).
    pub start: SourcePos,
    /// The words of the page that refer to notes, in the order of the lines and their words: one
    /// list for the page, so that a line without references costs nothing.
    pub notes: Vec<PageNote>,
    /// The words of the page in links, in the order of the lines and their words.
    pub links: Vec<PageLink>,
    /// The boxes of the cells of tables on the page, in the order of their rows and cells.
    pub cells: Vec<PageCell>,
    /// The lines ([`Page::elements`], in their order) that repeat words shown before: the header
    /// row of a table again at the top of a page it goes on to, and the labels of a table laid
    /// out as a list (the words of the header row before the words of each cell). They are no
    /// words of the source here: a search or a count of the words of a book leaves them out, and
    /// the page starts at its first other line ([`Page::start`]).
    pub repeats: Vec<u16>,
}

impl fmt::Debug for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // As derived, with `notes`, `links`, `cells` and `repeats` shown only when there are any, so that the debug
        // form of the pages without them, which tests hash into digests, is that of before the
        // fields.
        let mut page = f.debug_struct("Page");
        page.field("elements", &self.elements).field("start", &self.start);
        if !self.notes.is_empty() {
            page.field("notes", &self.notes);
        }
        if !self.links.is_empty() {
            page.field("links", &self.links);
        }
        if !self.cells.is_empty() {
            page.field("cells", &self.cells);
        }
        if !self.repeats.is_empty() {
            page.field("repeats", &self.repeats);
        }
        page.finish()
    }
}

impl Page {
    /// The text lines of the page with their positions, leaving out pictures.
    pub fn lines(&self) -> impl Iterator<Item = (&TextLine, i16, i16)> {
        self.elements.iter().filter_map(|element| match element {
            PageElement::Line { line, x, y } => Some((line, *x, *y)),
            PageElement::Image { .. } => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn superscripts_rise_and_subscripts_fall() {
        assert_eq!(LineWord::raise(Baseline::Normal, 20), 0);
        assert_eq!(LineWord::raise(Baseline::Super, 20), 10);
        assert_eq!(LineWord::raise(Baseline::Sub, 20), -5);
    }

    #[test]
    fn a_word_shows_rtl_and_size_only_when_set() {
        let word = LineWord::new(b"ab".to_vec(), 3, Style::Bold);
        assert_eq!(format!("{word:?}"), "LineWord { text: [97, 98], x: 3, style: Bold }");
        let word = LineWord { rtl: true, ..word };
        assert_eq!(format!("{word:?}"), "LineWord { text: [97, 98], x: 3, style: Bold, rtl: true }");
        let word = LineWord { rtl: false, size: -1, ..word };
        assert_eq!(format!("{word:?}"), "LineWord { text: [97, 98], x: 3, style: Bold, size: -1 }");
    }
}
