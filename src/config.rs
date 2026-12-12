//! Layout settings of the reader.

use crate::page::BlockStyle;

/// Everything that determines how a book is paginated. A page cache is valid only for the
/// configuration it was built with.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderConfig {
    pub font_id: i32,
    /// Factor applied to the font's line height.
    pub line_compression: f32,
    /// First-line indent: 0 none, 1 small, 2 normal, 3 large.
    pub indent_level: u8,
    /// Space between paragraphs: 1 a quarter line, 3 a full line, other values none.
    pub spacing_level: u8,
    pub paragraph_alignment: BlockStyle,
    pub hyphenation: bool,
    /// Lets text and Markdown files guess their language for hyphenation patterns. The C++
    /// reference dumps lay these files out without patterns, so page comparisons turn it off.
    pub plain_text_hyphenation: bool,
    pub show_images: bool,
    pub viewport_width: u16,
    pub viewport_height: u16,
}

impl RenderConfig {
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
