//! Laid-out content: lines of positioned words and pages of lines.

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
    /// Range of source word indexes in the line; pieces of a split word share its index.
    pub source_first: u32,
    pub source_last: u32,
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
