//! Text measurement used by the layout.

use paperust_fonts::{Dir, FontFamily, Run, Shaper, Spacing, Style, TextShaper};

/// Metrics of the font a block is laid out with.
pub trait TextMeasure {
    /// Width of a word in pixels.
    fn text_width(&self, text: &[u8], style: Style) -> i32;
    /// Width of a run of one direction, a word or a piece of one ([`crate::Typesetting::bidi`]);
    /// by default the width of the word, whatever its direction.
    fn run_width(&self, text: &[u8], style: Style, dir: Dir) -> i32 {
        let _ = dir;
        self.text_width(text, style)
    }
    /// Width of the space between words.
    fn space_width(&self) -> i32;
    /// Distance between baselines.
    fn line_height(&self) -> i32;
    /// Width of the first-line indent of a level of the settings: 1 an en space, 2 an em space,
    /// 3 both ([`crate::LayoutSettings::indent_level`]).
    fn indent_width(&self, level: u8) -> i32;
}

/// The spaces of the first-line indent of a level, as version 2 put them into the first word.
pub(crate) fn indent_text(level: u8) -> &'static str {
    match level {
        0 => "",
        2 => "\u{2003}",
        3 => "\u{2003}\u{2002}",
        _ => "\u{2002}",
    }
}

/// [`TextMeasure`] over a font family, measuring words with the [`Shaper`] the renderer draws
/// them with ([`TextShaper`]), so that the two cannot drift.
#[derive(Clone, Copy)]
pub struct FontMeasure<'a> {
    family: &'a FontFamily<'a>,
    shaper: TextShaper,
}

impl<'a> FontMeasure<'a> {
    /// Measures as the current layout does ([`crate::Typesetting::CURRENT`]).
    pub fn new(family: &'a FontFamily<'a>) -> Self {
        Self::with_shaper(family, crate::Typesetting::CURRENT.shaper())
    }

    /// Measures with the shaping of version 3 and `spacing`.
    pub fn with_spacing(family: &'a FontFamily<'a>, spacing: Spacing) -> Self {
        Self::with_shaper(family, TextShaper::version_3(spacing))
    }

    /// Measures words as `shaper` places them ([`crate::Typesetting::shaper`]).
    pub fn with_shaper(family: &'a FontFamily<'a>, shaper: TextShaper) -> Self {
        Self { family, shaper }
    }
}

impl TextMeasure for FontMeasure<'_> {
    fn text_width(&self, text: &[u8], style: Style) -> i32 {
        self.shaper.width(Run::ltr(text), self.family.font(style))
    }

    fn run_width(&self, text: &[u8], style: Style, dir: Dir) -> i32 {
        self.shaper.width(Run::new(text, dir), self.family.font(style))
    }

    fn space_width(&self) -> i32 {
        self.family.glyph(u32::from(b' '), Style::Regular).map_or(0, |glyph| i32::from(glyph.advance_x))
    }

    fn line_height(&self) -> i32 {
        i32::from(self.family.regular.advance_y())
    }

    /// The advances of the en and em spaces of the regular face.
    fn indent_width(&self, level: u8) -> i32 {
        // A font without these spaces: as wide as the renderer drew them in version 2, two
        // spaces for the em and one for the en.
        let advance = |cp: u32| self.family.glyph(cp, Style::Regular).map(|glyph| i32::from(glyph.advance_x));
        let space = advance(u32::from(b' '));
        let em = advance(0x2003).or(space.map(|space| 2 * space)).unwrap_or_else(|| self.line_height());
        let en = advance(0x2002).or(space).unwrap_or(em / 2);
        indent_text(level).chars().map(|space| if space == '\u{2003}' { em } else { en }).sum()
    }
}

#[cfg(test)]
mod tests {
    use paperust_fonts::EpdFont;

    use super::*;

    /// The layout measures Arabic and Thai words shaped, as the renderer draws them.
    #[test]
    fn measures_shaped_words_as_the_renderer() {
        // The small reader face of the firmware (Roboto, 2 bits per pixel), copied for the tests.
        let regular = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/fonts/reader_small.epdfont"));
        let family = &FontFamily::new(EpdFont::parse(regular).unwrap());
        let measure = FontMeasure::with_shaper(family, TextShaper::VERSION_3);
        let font = family.font(Style::Regular);
        let advance = |cp: u32| i32::from(font.glyph(cp).unwrap().advance_x);
        // Lam + Alef is one ligature glyph, narrower than the two letters unshaped.
        let ligature = measure.text_width("لا".as_bytes(), Style::Regular);
        assert_eq!(ligature, advance(0xFEFB));
        assert_ne!(ligature, advance(0x0644) + advance(0x0627));
        // A Thai mark takes no advance.
        assert_eq!(measure.text_width("กี่".as_bytes(), Style::Regular), advance(0x0E01));
        assert_eq!(measure.text_width(b"word", Style::Regular), font.text_width(b"word"));
        // Spacing changes neither Arabic nor Thai text, nor a font of version 1.
        let fine = FontMeasure::with_spacing(family, Spacing::FINE);
        for word in ["لا", "กี่", "word", "AVATAR"] {
            assert_eq!(
                fine.text_width(word.as_bytes(), Style::Regular),
                measure.text_width(word.as_bytes(), Style::Regular)
            );
        }
    }

    /// With advance widths a word is as wide as its advances; a right-to-left run as the same
    /// letters, whatever their order.
    #[test]
    fn measures_by_the_advances_with_advance_widths() {
        let regular = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/fonts/reader_small.epdfont"));
        let family = &FontFamily::new(EpdFont::parse(regular).unwrap());
        let shaper = TextShaper { spacing: Spacing::WHOLE, runs: true, advance_widths: true };
        let measure = FontMeasure::with_shaper(family, shaper);
        let font = family.font(Style::Regular);
        let advance = |cp: char| i32::from(font.glyph(u32::from(cp)).unwrap().advance_x);
        assert_eq!(measure.text_width(b"word", Style::Regular), "word".chars().map(advance).sum::<i32>());
        assert_ne!(
            measure.text_width(b"word", Style::Regular),
            FontMeasure::with_shaper(family, TextShaper::VERSION_3).text_width(b"word", Style::Regular)
        );
        // Arabic letters joined in a right-to-left run: Lam-Alef is one glyph.
        assert_eq!(
            measure.run_width("لا".as_bytes(), Style::Regular, Dir::Rtl),
            i32::from(font.glyph(0xFEFB).unwrap().advance_x)
        );
    }

    /// The indent is as wide as the spaces version 2 put into the first word.
    #[test]
    fn indents_by_the_advances_of_the_en_and_em_spaces() {
        let regular = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/fonts/reader_small.epdfont"));
        let family = &FontFamily::new(EpdFont::parse(regular).unwrap());
        let measure = FontMeasure::with_shaper(family, TextShaper::VERSION_3);
        let font = family.font(Style::Regular);
        let advance = |cp: u32| i32::from(font.glyph(cp).unwrap().advance_x);
        let widths: Vec<i32> = (0..4).map(|level| measure.indent_width(level)).collect();
        assert_eq!(widths, [0, advance(0x2002), advance(0x2003), advance(0x2003) + advance(0x2002)]);
    }
}
