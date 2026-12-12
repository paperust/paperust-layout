//! Text measurement used by the layout.

use paperust_fonts::{FontFamily, Style};
use paperust_text::Codepoints;

/// Metrics of the font a block is laid out with.
pub trait TextMeasure {
    /// Width of a word in pixels.
    fn text_width(&self, text: &[u8], style: Style) -> i32;
    /// Width of the space between words.
    fn space_width(&self) -> i32;
    /// Distance between baselines.
    fn line_height(&self) -> i32;
}

/// How [`FontMeasure`] turns glyphs into a width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WidthMode {
    /// Width of the bounding box of the drawn glyphs, as the firmware's renderer measures.
    BoundingBox,
    /// Sum of the glyph advances, as the `reader-test` tool of the C++ project measures. The
    /// reference page dumps in `testdata/golden/pages` were produced this way.
    AdvanceSum,
}

/// [`TextMeasure`] over a font family.
#[derive(Clone, Copy)]
pub struct FontMeasure<'a> {
    family: &'a FontFamily<'a>,
    mode: WidthMode,
}

impl<'a> FontMeasure<'a> {
    pub fn new(family: &'a FontFamily<'a>, mode: WidthMode) -> Self {
        Self { family, mode }
    }
}

impl TextMeasure for FontMeasure<'_> {
    fn text_width(&self, text: &[u8], style: Style) -> i32 {
        let font = self.family.font(style);
        match self.mode {
            WidthMode::BoundingBox => font.text_width(text),
            WidthMode::AdvanceSum => Codepoints::new(text)
                .filter_map(|cp| font.glyph(cp).or_else(|| font.glyph(u32::from(b'?'))))
                .map(|glyph| i32::from(glyph.advance_x))
                .sum(),
        }
    }

    fn space_width(&self) -> i32 {
        self.family.glyph(u32::from(b' '), Style::Regular).map_or(0, |glyph| i32::from(glyph.advance_x))
    }

    fn line_height(&self) -> i32 {
        i32::from(self.family.regular.advance_y())
    }
}
