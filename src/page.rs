//! Laid-out content: lines of positioned words and pages of lines.

use std::fmt;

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

/// A word and its horizontal position in the line: the left edge of the run it is drawn as.
/// With bidi ([`crate::Typesetting::bidi`]) a word of more than one direction is drawn as
/// several, one per piece of one direction, in the order of the text (their `x` give the order
/// on the line), and `rtl` says that the piece is drawn right to left.
#[derive(Clone, PartialEq, Eq)]
pub struct LineWord {
    pub text: Vec<u8>,
    pub x: u16,
    pub style: Style,
    pub rtl: bool,
}

/// As derived, with `rtl` shown only when it is set, so that the debug form of the pages that
/// have no right-to-left piece, which tests hash into digests, is that of before the field.
impl fmt::Debug for LineWord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut word = f.debug_struct("LineWord");
        word.field("text", &self.text).field("x", &self.x).field("style", &self.style);
        if self.rtl {
            word.field("rtl", &self.rtl);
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
    /// is found in any layout as the last page that starts at or before its position (the last
    /// of pages with equal starts).
    pub start: SourcePos,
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
    fn a_word_shows_rtl_only_when_set() {
        let word = LineWord { text: b"ab".to_vec(), x: 3, style: Style::Bold, rtl: false };
        assert_eq!(format!("{word:?}"), "LineWord { text: [97, 98], x: 3, style: Bold }");
        let word = LineWord { rtl: true, ..word };
        assert_eq!(format!("{word:?}"), "LineWord { text: [97, 98], x: 3, style: Bold, rtl: true }");
    }
}
