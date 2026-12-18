//! Layout settings of the reader.

use crate::page::BlockStyle;

/// Everything of the reader's settings that the paginator lays pages out by. The font is the
/// measure given to each batch, and whether pictures are shown is up to the image sink of the
/// source; a page cache keys on all of them together with [`LAYOUT_VERSION`].
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutSettings {
    /// Factor applied to the font's line height.
    pub line_compression: f32,
    /// First-line indent: 0 none, 1 small, 2 normal, 3 large.
    pub indent_level: u8,
    /// Space between paragraphs: 1 a quarter line, 3 a full line, other values none.
    pub spacing_level: u8,
    pub paragraph_alignment: BlockStyle,
    /// Hyphenation by patterns. Text and Markdown files guess their language for the patterns
    /// from the letters at their start.
    pub hyphenation: bool,
    pub viewport_width: u16,
    pub viewport_height: u16,
}

/// Changes whenever this crate lays the same words out differently (other line breaks,
/// positions or pages), gives the pages other starts in the source ([`crate::Page::start`]) or
/// stores pages differently, so that a page cache keyed on it does not take pages laid out by an
/// older version for current ones. Version 2 has the starts: they came with pages that did not
/// change, and the page cache of the reader that stores them has a format version of its own.
pub const LAYOUT_VERSION: u32 = 2;

impl LayoutSettings {
    /// Height of one text line in pixels for a font line height.
    pub fn line_height(&self, font_line_height: i32) -> i32 {
        (font_line_height as f32 * self.line_compression) as i32
    }

    /// Vertical space added between paragraphs.
    pub fn paragraph_spacing(&self, line_height: i32) -> i32 {
        match self.spacing_level {
            1 => line_height / 4,
            3 => line_height,
            _ => 0,
        }
    }
}
