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
    /// As the firmware's renderer measures: the bounding box of the drawn glyphs, or the sum of
    /// the advances of shaped Arabic and Thai text.
    BoundingBox,
    /// Sum of the glyph advances, unshaped, as the `reader-test` tool of the C++ project
    /// measures. The reference page dumps in `testdata/golden/pages` were produced this way.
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
            WidthMode::BoundingBox => font.render_width(text),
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

#[cfg(test)]
mod tests {
    use paperust_fonts::EpdFont;

    use super::*;

    /// The layout measures Arabic and Thai words shaped, as the renderer draws them; the
    /// `reader-test` measure does not shape.
    #[test]
    fn measures_shaped_words_as_the_renderer() {
        // The small reader face of the firmware (Roboto, 2 bits per pixel), copied for the tests.
        let regular = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/fonts/reader_small.epdfont"));
        let family = &FontFamily::new(EpdFont::parse(regular).unwrap());
        let firmware = FontMeasure::new(family, WidthMode::BoundingBox);
        let tool = FontMeasure::new(family, WidthMode::AdvanceSum);
        let font = family.font(Style::Regular);
        let advance = |cp: u32| i32::from(font.glyph(cp).unwrap().advance_x);
        // Lam + Alef is one ligature glyph.
        assert_eq!(firmware.text_width("لا".as_bytes(), Style::Regular), advance(0xFEFB));
        assert_eq!(tool.text_width("لا".as_bytes(), Style::Regular), advance(0x0644) + advance(0x0627));
        // A Thai mark takes no advance.
        assert_eq!(firmware.text_width("กี่".as_bytes(), Style::Regular), advance(0x0E01));
        assert_eq!(firmware.text_width(b"word", Style::Regular), font.text_width(b"word"));
    }
}
