//! Layout settings of the reader.

use paperust_fonts::{Spacing, TextShaper};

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

/// The typesetting rules that came with [`LAYOUT_VERSION`] 3, 4 and 5, each of which can be
/// turned off, so that a test shows which pages each one changes and why. With the rules of
/// version 3 alone ([`Typesetting::VERSION_3`]) the pages are those of version 3, with those of
/// version 4 ([`Typesetting::VERSION_4`]) those of version 4; the reader lays out with all of
/// them on ([`Typesetting::default`], [`Typesetting::VERSION_5`]).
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
    /// Version 4: the glyphs of a word advance by the font's advances in sixteenths of a pixel,
    /// each drawn at the pixel nearest its pen position ([`Spacing::fractional`]). Off, by
    /// the whole-pixel advances, as in versions 2 and 3. A font of version 1 has only those.
    /// The measure and the renderer take it from [`Typesetting::spacing`].
    pub fractional_advances: bool,
    /// Version 4: the kerning pairs of the font move the glyphs of a word closer or apart
    /// ([`Spacing::kerning`]). Off, no kerning, as in versions 2 and 3; a font of version 1 has
    /// none.
    pub kerning: bool,
    /// Version 4: a word is as wide as its advance, where the pen ends after its last glyph
    /// ([`TextShaper::advance_widths`]), so the space between two words is the font's space
    /// and side bearings. Off, as wide as the box of its ink from its origin (Arabic and Thai
    /// words: the sum of their advances), as in versions 2 and 3.
    pub advance_widths: bool,
    /// Version 4: bidi (UAX #9, `paperust_text::bidi`). A paragraph is right to left by its
    /// `Direction` event, or else by its first strong character; its words are resolved into
    /// levels with the words around them, a word of more than one level is drawn in pieces of
    /// one, and each line is reordered: Hebrew and Arabic read from the right, Latin words and
    /// numbers among them from the left. Words are shaped in runs of one direction
    /// ([`TextShaper::runs`]). Off, as in versions 2 and 3: a right-to-left paragraph only puts
    /// its words from the right in their order, Arabic words are put in their own visual order
    /// and other words (Hebrew among them) are drawn left to right.
    pub bidi: bool,
    /// Version 4: line breaking inside words of Chinese, Japanese and Korean text by UAX #14
    /// (`paperust_text::linebreak`), with kinsoku: a word breaks only next to an ideographic
    /// character, and not where a line would start with closing punctuation, a small kana or
    /// a prolonged sound mark, nor end with opening punctuation; its pieces are glued, with no
    /// space between them (a justified line stretches them like spaces). Off, as in versions
    /// 2 and 3: every CJK character is a word of its own, with a space before it.
    pub cjk_breaks: bool,
    /// Version 5: headings at larger sizes of the font ([`HEADING_SIZES`]): a heading block
    /// (`Role::Heading`) without a size of its own ([`paperust_doc::Block::size`]) is drawn at
    /// the size of the font nearest to that of its level (up to two sizes up, limited by the
    /// largest size of the font), its lines as tall as that size's.
    /// Off, at the size of the body text, as in version 4. A font of one size draws every
    /// heading at that size either way.
    pub heading_sizes: bool,
    /// Version 5: a run with `glue` goes on the word of the run before, cut from it by markup
    /// only (`note<sup>12</sup>`, `<span>T</span>he`, `<b>bold</b>er`): no space between the
    /// two, no line break, as one word, each part in its own face. Off, the run starts a new
    /// word, as in version 4.
    pub joined_runs: bool,
    /// Version 6: tables ([`paperust_doc::Event::TableStart`]) laid out as rows of cells, the
    /// columns as wide as their words ask within the page, a thin frame around each cell, the
    /// header row again at the top of each page the table goes on to; a table too wide for the
    /// page as a list, each cell under the words of its column's header. Off, each cell is a
    /// paragraph of its own.
    pub tables: bool,
}

/// The size of a heading of each level from 1 to 6 in percent of the body text, with
/// [`Typesetting::heading_sizes`]: two and one steps up the four sizes of the built-in reader
/// font (25, 29, 33 and 38 px apart by about 15 %) for the first two levels, the body size for
/// the others, which stand out by their bold face. A size past the largest of the font is the
/// largest.
pub const HEADING_SIZES: [u16; 6] = [132, 115, 100, 100, 100, 100];

/// The size of a heading of `level` ([`HEADING_SIZES`]); levels past 6 are those of 6.
pub fn heading_size(level: u8) -> u16 {
    HEADING_SIZES[usize::from(level.clamp(1, 6)) - 1]
}

/// The line height of an `line_height` ([`paperust_doc::Block::line_height`], in percent of
/// the font size, as CSS gives it) in percent of the line height of the font: the font's own
/// line height is taken for CSS `normal`, 1.2 times the size, and a line is never set closer
/// than that nor more than twice as far apart.
pub fn line_height_scale(line_height: u16) -> u16 {
    (u32::from(line_height) * 100 / NORMAL_LINE_HEIGHT).clamp(100, 200) as u16
}

/// CSS `line-height: normal`, in percent of the font size: about what the fonts give.
const NORMAL_LINE_HEIGHT: u32 = 120;

impl Typesetting {
    /// Every rule on: the pages of the current version.
    pub const CURRENT: Self = Self::VERSION_6;

    /// The rules of version 5, without the tables of version 6: the pages of version 5.
    pub const VERSION_5: Self = Self {
        hyphen_flag: true,
        spread_leftover: true,
        indent_box: true,
        widows_orphans: true,
        keep_with_next: true,
        fractional_advances: true,
        kerning: true,
        advance_widths: true,
        bidi: true,
        cjk_breaks: true,
        heading_sizes: true,
        joined_runs: true,
        tables: false,
    };

    /// Every rule on: the pages of version 6, with tables.
    pub const VERSION_6: Self = Self { tables: true, ..Self::VERSION_5 };

    /// The rules of version 4, without those of version 5: the pages of version 4, kept for the
    /// tests that show what version 5 changed.
    pub const VERSION_4: Self = Self { heading_sizes: false, joined_runs: false, ..Self::VERSION_5 };

    /// The rules of version 3, without those of versions 4 and 5: the pages of version 3, kept
    /// for the tests that show what version 4 changed.
    pub const VERSION_3: Self = Self {
        fractional_advances: false,
        kerning: false,
        advance_widths: false,
        bidi: false,
        cjk_breaks: false,
        ..Self::VERSION_4
    };

    /// The rules as bits, in a fixed order, for a cache key.
    pub fn bits(&self) -> u32 {
        let Self {
            hyphen_flag,
            spread_leftover,
            indent_box,
            widows_orphans,
            keep_with_next,
            fractional_advances,
            kerning,
            advance_widths,
            bidi,
            cjk_breaks,
            heading_sizes,
            joined_runs,
            tables,
        } = *self;
        u32::from(hyphen_flag)
            | u32::from(spread_leftover) << 1
            | u32::from(indent_box) << 2
            | u32::from(widows_orphans) << 3
            | u32::from(keep_with_next) << 4
            | u32::from(fractional_advances) << 5
            | u32::from(kerning) << 6
            | u32::from(advance_widths) << 7
            | u32::from(bidi) << 8
            | u32::from(cjk_breaks) << 9
            | u32::from(heading_sizes) << 10
            | u32::from(joined_runs) << 11
            | u32::from(tables) << 12
    }

    /// How the glyphs of a word are spaced when it is measured and drawn.
    pub fn spacing(&self) -> Spacing {
        Spacing { fractional: self.fractional_advances, kerning: self.kerning }
    }

    /// The shaper that measures the words ([`crate::FontMeasure::with_shaper`]) and that the
    /// renderer draws them with: the spacing, runs of one direction with [`Self::bidi`], and
    /// [`Self::advance_widths`].
    pub fn shaper(&self) -> TextShaper {
        TextShaper { spacing: self.spacing(), runs: self.bidi, advance_widths: self.advance_widths }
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
/// Version 3 has the rules of [`Typesetting`] up to `keep_with_next`, version 4 the fractional
/// advances, the kerning, the advance widths, bidi and the CJK line breaks, version 5 the
/// typographic scale: the sizes of headings ([`Typesetting::heading_sizes`]) and those that the
/// source gives blocks and runs (`Block::size`, `Block::line_height`, `InlineStyle::size` and
/// `small_caps`), drawn at the nearest size of the font, version 6 tables
/// ([`Typesetting::tables`]: rows of framed cells, [`crate::Page::cells`] and
/// [`crate::Page::repeats`]).
pub const LAYOUT_VERSION: u32 = 6;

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
