//! Laid-out content: lines of positioned words and pages of lines.

use paperust_doc::SourcePos;
use paperust_fonts::Style;

/// Alignment of the lines of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockStyle {
    Justified,
    Left,
    Center,
    Right,
}

/// A word and its horizontal position in the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineWord {
    pub text: Vec<u8>,
    pub x: u16,
    pub style: Style,
}

/// One line of text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextLine {
    pub words: Vec<LineWord>,
    pub style: BlockStyle,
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
    pub elements: Vec<PageElement>,
    /// Where the page starts in the source: the position of its first word, or of its first
    /// picture if a picture comes first. The pieces of a word split by hyphenation have the
    /// position of the word, so a page that starts with the end of a word starts at that word.
    /// A page without words or pictures (an empty last page of an HTML part) starts at the
    /// event that ended it. The starts of the pages of a book never go back. They are positions
    /// of words, which do not depend on the fonts or the settings, so the page that holds a word
    /// is found in any layout as the last page that starts at or before its position.
    pub start: SourcePos,
}

/// Where something of the source is in the pages: the page, and the position of the first word
/// or picture there that belongs to it (a chapter, an anchor, a file of the book). The page
/// holds for this layout only; the position holds for any, as the last page that starts at or
/// before it ([`Page::start`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    pub page: u32,
    pub pos: SourcePos,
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
