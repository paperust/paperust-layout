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
    /// The size step of the font nearest to `percent` of the size of the step `from`: 0 is the
    /// size of the body text (this measure), 1 the next larger size of the font, -1 the next
    /// smaller. By default the font has one size, and every size is step 0.
    fn size_step(&self, from: i8, percent: u16) -> i8 {
        let _ = (from, percent);
        0
    }
    /// The measure of the size `step` ([`TextMeasure::size_step`]); `None` for step 0 and for
    /// a step the font does not have.
    fn at_step(&self, step: i8) -> Option<&dyn TextMeasure> {
        let _ = step;
        None
    }
}

/// The measure of the size `step` of `measure`: `measure` itself for step 0, or for a step it
/// does not have.
pub(crate) fn sized(measure: &dyn TextMeasure, step: i8) -> &dyn TextMeasure {
    if step == 0 { measure } else { measure.at_step(step).unwrap_or(measure) }
}

/// The size of the capitals that stand for lowercase letters in small capitals
/// ([`paperust_doc::InlineStyle::small_caps`]), in percent of the size of the word: the next
/// smaller of the built-in sizes.
pub const SMALL_CAPS_PERCENT: u16 = 80;

/// Calls `f` with the runs of a word in small capitals, in their order: the text as drawn and
/// whether it was of lowercase letters, which are drawn as capitals of the smaller size
/// ([`SMALL_CAPS_PERCENT`]); the other characters are drawn as they are. A combining mark goes
/// with the run of the letter before it. Text that is no UTF-8 is decoded leniently.
pub(crate) fn small_caps_runs(text: &[u8], mut f: impl FnMut(&[u8], bool)) {
    let mut run = Vec::with_capacity(text.len() + 4);
    let mut lower = None;
    for cp in paperust_text::Codepoints::new(text) {
        let ch = char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER);
        let is_lower = if is_combining_mark(cp) {
            lower.unwrap_or(false)
        } else {
            // A letter with a capital of its own: one table, not two.
            !ch.to_uppercase().eq(std::iter::once(ch))
        };
        if let Some(was) = lower
            && was != is_lower
        {
            f(&run, was);
            run.clear();
        }
        lower = Some(is_lower);
        let mut buffer = [0; 4];
        if is_lower && !is_combining_mark(cp) {
            for upper in ch.to_uppercase() {
                run.extend_from_slice(upper.encode_utf8(&mut buffer).as_bytes());
            }
        } else {
            run.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
        }
    }
    if let Some(was) = lower {
        f(&run, was);
    }
}

/// The combining diacritical marks of the blocks that Latin, Greek and Cyrillic text uses.
fn is_combining_mark(cp: u32) -> bool {
    matches!(cp, 0x0300..=0x036F | 0x0483..=0x0489 | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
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

/// The most sizes of a font a [`FontMeasure`] holds.
pub const MAX_SIZES: usize = 8;

/// [`TextMeasure`] over a font family, measuring words with the [`Shaper`] the renderer draws
/// them with ([`TextShaper`]), so that the two cannot drift; over the families of the sizes of
/// a font, measuring each size step with its family ([`FontMeasure::with_sizes`]).
#[derive(Clone, Copy)]
pub struct FontMeasure<'a> {
    /// The families of the sizes, from the smallest; `None` past the last.
    sizes: [Option<FaceMeasure<'a>>; MAX_SIZES],
    /// The size of the body text.
    base: usize,
}

/// [`TextMeasure`] over the family of one size.
#[derive(Clone, Copy)]
struct FaceMeasure<'a> {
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

    /// Measures words as `shaper` places them ([`crate::Typesetting::shaper`]), in a font of one
    /// size.
    pub fn with_shaper(family: &'a FontFamily<'a>, shaper: TextShaper) -> Self {
        let mut sizes = [None; MAX_SIZES];
        sizes[0] = Some(FaceMeasure { family, shaper });
        Self { sizes, base: 0 }
    }

    /// Measures words as `shaper` places them in a font of several sizes: `families` from the
    /// smallest size to the largest (the first [`MAX_SIZES`]), the body text in `base` (the last
    /// if past it). The size of a family is its line height. `None` without a family.
    pub fn with_sizes(families: &[&'a FontFamily<'a>], base: usize, shaper: TextShaper) -> Option<Self> {
        let mut sizes = [None; MAX_SIZES];
        for (size, family) in sizes.iter_mut().zip(families) {
            *size = Some(FaceMeasure { family, shaper });
        }
        let count = families.len().min(MAX_SIZES);
        (count > 0).then(|| Self { sizes, base: base.min(count - 1) })
    }

    /// The measure of the size at `index`, or of the body text past the last.
    fn face(&self, index: usize) -> &FaceMeasure<'a> {
        // The constructors put the body text in a size the font has.
        let body = || self.sizes[self.base].as_ref().expect("the body text has a size");
        self.sizes.get(index).and_then(Option::as_ref).unwrap_or_else(body)
    }

    /// The index of the size `step`, if the font has it.
    fn index(&self, step: i8) -> Option<usize> {
        let index = usize::try_from(self.base as isize + isize::from(step)).ok()?;
        self.sizes.get(index)?.as_ref().map(|_| index)
    }
}

impl TextMeasure for FontMeasure<'_> {
    fn text_width(&self, text: &[u8], style: Style) -> i32 {
        self.face(self.base).text_width(text, style)
    }

    fn run_width(&self, text: &[u8], style: Style, dir: Dir) -> i32 {
        self.face(self.base).run_width(text, style, dir)
    }

    fn space_width(&self) -> i32 {
        self.face(self.base).space_width()
    }

    fn line_height(&self) -> i32 {
        self.face(self.base).line_height()
    }

    fn indent_width(&self, level: u8) -> i32 {
        self.face(self.base).indent_width(level)
    }

    /// The size whose line height is nearest, as a ratio, to `percent` of that of `from` (the
    /// body text if the font has no such step); of sizes as near, `from`, else the smallest.
    fn size_step(&self, from: i8, percent: u16) -> i8 {
        let from = self.index(from).unwrap_or(self.base);
        let target = i64::from(self.face(from).line_height()) * i64::from(percent);
        // How far a size is from the target, as the larger over the smaller of the two: a
        // fraction, compared by cross-multiplying, so that every platform picks the same.
        let distance = |height: i32| {
            let height = i64::from(height.max(1)) * 100;
            (height.max(target), height.min(target).max(1))
        };
        let mut best = (from, distance(self.face(from).line_height()));
        for (index, face) in self.sizes.iter().enumerate() {
            let Some(face) = face else { break };
            let (high, low) = distance(face.line_height());
            let (best_high, best_low) = best.1;
            if high * best_low < best_high * low {
                best = (index, (high, low));
            }
        }
        (best.0 as isize - self.base as isize) as i8
    }

    fn at_step(&self, step: i8) -> Option<&dyn TextMeasure> {
        if step == 0 {
            return None;
        }
        let index = self.index(step)?;
        self.sizes[index].as_ref().map(|face| face as &dyn TextMeasure)
    }
}

impl TextMeasure for FaceMeasure<'_> {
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

    /// A measure of several sizes measures each step with its family, and finds the step
    /// nearest to a size by the ratio of the line heights; a font of one size has step 0 only.
    #[test]
    fn sizes_are_found_by_their_line_heights() {
        let regular = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/fonts/reader_small.epdfont"));
        let family = &FontFamily::new(EpdFont::parse(regular).unwrap());
        let shaper = TextShaper::VERSION_3;
        let one = FontMeasure::with_shaper(family, shaper);
        assert_eq!((one.size_step(0, 200), one.size_step(0, 50)), (0, 0));
        assert!(one.at_step(1).is_none() && one.at_step(0).is_none());
        // Three sizes of the same face: as near as each other, so the step stays.
        let same = FontMeasure::with_sizes(&[family, family, family], 1, shaper).unwrap();
        assert_eq!((same.size_step(0, 150), same.size_step(1, 50)), (0, 1));
        assert!(same.at_step(1).is_some() && same.at_step(2).is_none() && same.at_step(-2).is_none());
        assert_eq!(same.at_step(-1).unwrap().line_height(), one.line_height());
        assert!(FontMeasure::with_sizes(&[], 0, shaper).is_none());
        // The body text past the last size is the last.
        let past = FontMeasure::with_sizes(&[family], 5, shaper).unwrap();
        assert_eq!(past.text_width(b"word", Style::Regular), one.text_width(b"word", Style::Regular));
    }

    /// The runs of small capitals: lowercase letters made capitals, marks with their letter.
    #[test]
    fn small_capitals_run_by_case() {
        let mut runs = Vec::new();
        small_caps_runs("Straße 12é\u{301}x".as_bytes(), |run, lower| {
            runs.push((String::from_utf8_lossy(run).into_owned(), lower))
        });
        assert_eq!(
            runs,
            [("S".into(), false), ("TRASSE".into(), true), (" 12".into(), false), ("É\u{301}X".into(), true)]
        );
        let mut runs = Vec::new();
        small_caps_runs(b"ABC", |run, lower| runs.push((run.to_vec(), lower)));
        assert_eq!(runs, [(b"ABC".to_vec(), false)]);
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
