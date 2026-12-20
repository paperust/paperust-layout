//! Laid-out content: lines of positioned words and pages of lines.

use std::fmt;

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
#[derive(Clone, PartialEq, Eq)]
pub struct TextLine {
    pub words: Vec<LineWord>,
    pub style: BlockStyle,
    /// The words of the line that are references to notes ([`paperust_doc::Event::NoteRef`]),
    /// in the order of the words.
    pub notes: Vec<LineNote>,
}

impl TextLine {
    /// A line of these words, without notes.
    pub fn new(words: Vec<LineWord>, style: BlockStyle) -> Self {
        Self { words, style, notes: Vec::new() }
    }
}

impl fmt::Debug for TextLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // As derived, with `notes` shown only when there are any, so that the debug form of the
        // pages without them, which tests hash into digests, is that of before the field.
        let mut line = f.debug_struct("TextLine");
        line.field("words", &self.words).field("style", &self.style);
        if !self.notes.is_empty() {
            line.field("notes", &self.notes);
        }
        line.finish()
    }
}

/// A word of a line that refers to a note: the index of the word in [`TextLine::words`] (of a
/// word drawn in pieces, the last piece) and the note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineNote {
    pub word: u16,
    pub note: NoteId,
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
