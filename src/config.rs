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
    /// The typesetting rules of this version, each of which can be turned off.
    pub typesetting: Typesetting,
}

/// The typesetting rules that came with [`LAYOUT_VERSION`] 3, each of which can be turned off,
/// so that a test shows which pages each one changes and why. With all of them off
/// ([`Typesetting::VERSION_2`]) the pages are those of version 2; the reader lays out with all of
/// them on ([`Typesetting::default`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Typesetting {
    /// The first piece of a word split at a line end carries a flag that shows its hyphen, and
    /// the layout joins the pieces again by it. Off, a soft hyphen (U+00AD) at the end of the
    /// piece marks it, as in version 2, so that a word of the content that ends with a soft
    /// hyphen is joined to the word after it.
    pub hyphen_flag: bool,
    /// A justified line spreads the pixels that the width of the line left over after dividing
    /// it among its gaps, one to each of that many gaps evenly along the line, so that its last
    /// word ends at the right edge. Off, they are dropped, as in version 2: the last word ends up
    /// to a pixel per gap short of the edge.
    pub spread_leftover: bool,
    /// The first-line indent is space the line keeps before its first word (after it, from
    /// the right, in a right-to-left line), as wide as the en and em spaces of the setting in
    /// the font ([`crate::TextMeasure::indent_width`]). Off, the layout puts those spaces into
    /// the text of the first word, as in version 2: a font without them draws `?`, and a
    /// right-to-left line has its indent on the left of its first word.
    pub indent_box: bool,
    /// Widows and orphans: a page does not end with the first line of a paragraph (or of a piece
    /// of one, after a line break or a picture) alone, and the next does not start with its last
    /// line alone. The line before such a last line, or such a first line, goes to the next page
    /// with it, unless that would leave the page empty. Off, a page ends wherever its last line
    /// fits, as in version 2.
    pub widows_orphans: bool,
    /// Keep with next: a heading does not end a page. When the first line of the block after a
    /// heading goes to the next page (it does not fit, or [`Self::widows_orphans`] moves it),
    /// the heading goes with it, and the headings right before that one too, four lines at
    /// most, unless that would leave the page empty. Off, a heading may be the last line of a page, as in version 2.
    pub keep_with_next: bool,
}

impl Typesetting {
    /// Every rule on: the pages of the current version.
    pub const CURRENT: Self =
        Self { hyphen_flag: true, spread_leftover: true, indent_box: true, widows_orphans: true, keep_with_next: true };

    /// Every rule off: the pages of version 2.
    pub const VERSION_2: Self = Self {
        hyphen_flag: false,
        spread_leftover: false,
        indent_box: false,
        widows_orphans: false,
        keep_with_next: false,
    };

    /// The rules as bits, in a fixed order, for a cache key.
    pub fn bits(&self) -> u32 {
        let Self { hyphen_flag, spread_leftover, indent_box, widows_orphans, keep_with_next } = *self;
        u32::from(hyphen_flag)
            | u32::from(spread_leftover) << 1
            | u32::from(indent_box) << 2
            | u32::from(widows_orphans) << 3
            | u32::from(keep_with_next) << 4
    }
}

impl Default for Typesetting {
    fn default() -> Self {
        Self::CURRENT
    }
}

/// Changes whenever this crate lays the same words out differently (other line breaks,
/// positions or pages), gives the pages other starts in the source ([`crate::Page::start`]) or
/// stores pages differently, so that a page cache keyed on it does not take pages laid out by an
/// older version for current ones. Version 2 has the starts: they came with pages that did not
/// change, and the page cache of the reader that stores them has a format version of its own.
/// Version 3 has the rules of [`Typesetting`].
pub const LAYOUT_VERSION: u32 = 3;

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
