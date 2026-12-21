//! Line breaking of one block of text.

use std::collections::VecDeque;
use std::ops::RangeInclusive;

use paperust_doc::{Baseline, Direction, NoteId, SourcePos};
use paperust_fonts::Style;
use paperust_hyphen::Hyphenator;
use paperust_text::bidi::{self, Context, Dir};
use paperust_text::{Codepoints, Scripts, linebreak};

use crate::config::Typesetting;
use crate::measure::{SMALL_CAPS_PERCENT, TextMeasure, indent_text, sized, small_caps_runs};
use crate::page::{BlockStyle, LineWord, LinkTarget, TextLine};

/// Upper bound on the words laid out in one pass. A longer block is laid out in windows of this
/// size, so the working memory stays bounded for pathological "paragraphs" such as source files.
pub const MAX_WORDS_PER_BLOCK: usize = 512;

/// Soft hyphen (U+00AD) in UTF-8: a break point the content marks inside a word.
const SOFT_HYPHEN: &[u8] = b"\xC2\xAD";

/// Punctuation that attaches to the previous word without a space.
const ATTACHING_PUNCTUATION: [&[u8]; 10] =
    [b".", b",", b"!", b"?", b";", b":", b"\"", b"'", "\u{2019}".as_bytes(), "\u{201D}".as_bytes()];

/// True if the word consists only of attaching punctuation.
fn is_attaching_punctuation(word: &[u8]) -> bool {
    let mut rest = word;
    while !rest.is_empty() {
        match ATTACHING_PUNCTUATION.iter().find(|mark| rest.starts_with(mark)) {
            Some(mark) => rest = &rest[mark.len()..],
            None => return false,
        }
    }
    !word.is_empty()
}

/// The rightmost of `count` break candidates, in ascending order, that `exact` accepts, scanning
/// down from the right as the C++ layout does, but starting only where `bound` still holds.
///
/// `bound(i)` is a cheap necessary condition for candidate `i` that holds for a leading run of
/// candidates: "the piece fits even without its hyphen". Widths that only grow with the piece
/// make it so, and the glyph-box width of unshaped text does: each further glyph can only widen
/// the box. Candidates right of that run cannot pass `exact`, so skipping them changes nothing. A binary search finds the run's end, so a
/// word of n candidates costs log n measurements instead of n.
///
/// Shaped Arabic and Thai text breaks that assumption (a Lam-Alef pair is narrower than its
/// Lam), so for a `word` with them every candidate is tried, as C++ does for every word.
fn rightmost_fit<T>(
    word: &[u8],
    count: usize,
    bound: impl Fn(usize) -> bool,
    mut exact: impl FnMut(usize) -> Option<T>,
) -> Option<T> {
    let scripts = Scripts::detect(word);
    if scripts.arabic || scripts.thai {
        return (0..count).rev().find_map(&mut exact);
    }
    let (mut low, mut high) = (0, count);
    while low < high {
        let middle = low + (high - low) / 2;
        if bound(middle) {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    (0..low).rev().find_map(&mut exact)
}

fn soft_hyphen_positions(word: &[u8]) -> Vec<usize> {
    word.windows(2).enumerate().filter(|(_, pair)| *pair == SOFT_HYPHEN).map(|(index, _)| index).collect()
}

fn strip_soft_hyphens(word: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(word.len());
    let mut i = 0;
    while i < word.len() {
        if word[i..].starts_with(SOFT_HYPHEN) {
            i += 2;
        } else {
            result.push(word[i]);
            i += 1;
        }
    }
    result
}

/// CJK ideographs, kana, hangul and fullwidth forms: a line may break between any two of them.
fn is_cjk(cp: u32) -> bool {
    matches!(
        cp,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x3040..=0x309F | 0x30A0..=0x30FF | 0xAC00..=0xD7AF
            | 0x2_0000..=0x2_A6DF | 0xFF00..=0xFFEF
    )
}

fn push_codepoint(out: &mut Vec<u8>, cp: u32) {
    // `Codepoints` yields only scalar values.
    let ch = char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER);
    out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
}

/// The pieces of one level of a word of a paragraph of `level` with `context` around it, as
/// byte ranges with their level, in the order of the text. A word longer than the levels can
/// be resolved for (more code points than bytes, which cannot be) is one piece.
fn bidi_pieces(text: &[u8], level: u8, context: &Context) -> Vec<(usize, usize, u8)> {
    let mut levels = vec![0; text.len()];
    let Some(count) = bidi::resolve(text, level, context, &mut levels) else {
        return vec![(0, text.len(), level)];
    };
    let mut pieces: Vec<(usize, usize, u8)> = Vec::new();
    let mut codepoints = Codepoints::new(text);
    for &cp_level in &levels[..count] {
        let start = text.len() - codepoints.rest().len();
        codepoints.next();
        let end = text.len() - codepoints.rest().len();
        match pieces.last_mut() {
            Some(last) if last.2 == cp_level => last.1 = end,
            _ => pieces.push((start, end, cp_level)),
        }
    }
    if pieces.is_empty() {
        pieces.push((0, text.len(), level));
    }
    pieces
}

/// How a word is drawn: its style, its size, whether in small capitals, and where against the
/// baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Face {
    pub style: Style,
    /// The size step ([`TextMeasure::size_step`]): 0 the size of the body text. A step past
    /// those a word keeps (-8 to 7) is the nearest of them.
    pub size: i8,
    /// Lowercase letters are drawn as capitals of the next smaller size
    /// ([`crate::measure::SMALL_CAPS_PERCENT`]), as runs of their own.
    pub small_caps: bool,
    /// Raised or lowered ([`LineWord::baseline`]).
    pub baseline: Baseline,
}

impl Face {
    /// A face of `style` at the size of the body text.
    pub const fn new(style: Style) -> Self {
        Self { style, size: 0, small_caps: false, baseline: Baseline::Normal }
    }
}

#[derive(Debug, Clone)]
struct Word {
    text: Vec<u8>,
    /// The position of the word in the source ([`ParsedText::add_word`]), kept as its two
    /// fields so that a word takes no more room than without it. The pieces of a word split at
    /// a line end, or because it is wider than the line, keep the position of the word.
    spine: u16,
    byte: u32,
    /// [`HYPHEN_AFTER`], [`GLUED`], [`SMALL_CAPS`], [`JOINED`], [`NOTE`], [`LINK`], [`PIECE`], the size step in four bits
    /// ([`SIZE_SHIFT`]), the style in two ([`STYLE_SHIFT`]) and the baseline in two
    /// ([`BASELINE_SHIFT`]), in two bytes so that a word takes no more room (32 bytes).
    flags: u16,
}

/// The first piece of a word split at a line end, shown with a hyphen after it; the rest of the
/// word is the next word, so an interrupted layout joins the two again.
const HYPHEN_AFTER: u16 = 1;
/// A piece of a word split at a break opportunity inside it ([`Typesetting::cjk_breaks`]): no
/// space before it, but a line may start with it.
const GLUED: u16 = 2;
/// The word is in small capitals ([`Face::small_caps`]).
const SMALL_CAPS: u16 = 4;
/// The word goes on the word before it, cut from it by markup only (a run with `glue`,
/// [`Typesetting::joined_runs`]): no space before it and no line break, as one word.
const JOINED: u16 = 8;
/// The size step of the word, a signed number in four bits of its flags.
const SIZE_SHIFT: u16 = 4;
/// The style of the word, in two bits of its flags.
const STYLE_SHIFT: u16 = 8;
/// The baseline of the word, in two bits of its flags.
const BASELINE_SHIFT: u16 = 10;
/// The word is a reference to a note ([`ParsedText::mark_note`]): of a word split into pieces,
/// the last piece.
const NOTE: u16 = 1 << 12;
/// The word is in a link ([`ParsedText::start_link`]): every piece of it.
const LINK: u16 = 1 << 13;
/// The word is the first of its link: of a word split into pieces, the first piece.
const LINK_START: u16 = 1 << 14;
/// A piece of a word wider than a line in a cell, split before the layout
/// ([`ParsedText::in_cell`]): not split again at a line end.
const PIECE: u16 = 1 << 15;

impl Word {
    fn new(text: Vec<u8>, face: Face, pos: SourcePos) -> Self {
        let size = u16::from(face.size.clamp(-8, 7) as u8 & 0xF) << SIZE_SHIFT;
        let style = match face.style {
            Style::Regular => 0,
            Style::Bold => 1,
            Style::Italic => 2,
            Style::BoldItalic => 3,
        } << STYLE_SHIFT;
        let baseline = match face.baseline {
            Baseline::Normal => 0,
            Baseline::Super => 1,
            Baseline::Sub => 2,
        } << BASELINE_SHIFT;
        let flags = size | style | baseline | if face.small_caps { SMALL_CAPS } else { 0 };
        Self { text, spine: pos.spine, byte: pos.byte, flags }
    }

    fn face(&self) -> Face {
        let style = match (self.flags >> STYLE_SHIFT) & 3 {
            0 => Style::Regular,
            1 => Style::Bold,
            2 => Style::Italic,
            _ => Style::BoldItalic,
        };
        let baseline = match (self.flags >> BASELINE_SHIFT) & 3 {
            1 => Baseline::Super,
            2 => Baseline::Sub,
            _ => Baseline::Normal,
        };
        // The four bits of the size, sign-extended.
        let size = (((self.flags >> SIZE_SHIFT) as u8) << 4) as i8 >> 4;
        Face { style, size, small_caps: self.flags & SMALL_CAPS != 0, baseline }
    }

    fn joined(&self) -> bool {
        self.flags & JOINED != 0
    }

    /// No space before the word: glued or joined.
    fn tight(&self) -> bool {
        self.flags & (GLUED | JOINED) != 0
    }

    fn hyphen_after(&self) -> bool {
        self.flags & HYPHEN_AFTER != 0
    }

    fn set_hyphen_after(&mut self, on: bool) {
        self.flags = if on { self.flags | HYPHEN_AFTER } else { self.flags & !HYPHEN_AFTER };
    }

    fn glued(&self) -> bool {
        self.flags & GLUED != 0
    }

    fn is_note(&self) -> bool {
        self.flags & NOTE != 0
    }

    /// Hands the mark of a note on to `last`, the last piece of the word split from it.
    fn pass_note(&mut self, last: &mut Word) {
        last.flags |= self.flags & NOTE;
        self.flags &= !NOTE;
    }

    fn pos(&self) -> SourcePos {
        SourcePos::new(self.spine, self.byte)
    }

    /// A piece of this word, at its position, in its face, in its link (not its first word).
    fn piece(&self, text: Vec<u8>) -> Self {
        let mut piece = Self::new(text, self.face(), self.pos());
        piece.flags |= self.flags & LINK;
        piece
    }

    /// The text as it is drawn: with its hyphen, if it has one.
    fn into_shown(self) -> Vec<u8> {
        let hyphen = self.hyphen_after();
        let mut text = self.text;
        if hyphen {
            text.push(b'-');
        }
        text
    }
}

/// Where a line is in its block, as the line breaking hands it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineInfo {
    /// The positions of its first and last words.
    pub words: RangeInclusive<SourcePos>,
    /// The first line of the block.
    pub first: bool,
    /// The last line of the block, as far as it has words.
    pub last: bool,
    /// The words of the line that refer to notes and the words of its links; the paginator moves
    /// them to the page. `None` on most lines.
    pub marks: Option<Box<LineMarks>>,
}

/// The references to notes and the links of a line ([`LineInfo::marks`]), boxed: one pointer in
/// the line, so that a line waiting for its page (the lines of a long block past the page limit)
/// costs 8 bytes more, not the 48 of two vectors.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LineMarks {
    /// The words that refer to notes: the index of each in [`TextLine::words`], and its note.
    pub notes: Vec<(u16, NoteId)>,
    /// The links: the first and last index in [`TextLine::words`] of each run of words of one
    /// link, and where it leads, in the order of the words.
    pub links: Vec<(u16, u16, LinkTarget)>,
}

/// The breaks and widths of the lines of a pass.
struct Lines<'a> {
    breaks: &'a [usize],
    widths: &'a [u16],
    page_width: i32,
    space_width: i32,
}

/// A line among the words of a pass.
struct LineSpan {
    /// Its first word, from the start of the pass.
    start: usize,
    count: usize,
    /// The indent before its first word.
    indent: i32,
    /// The last line of the pass.
    last: bool,
}

/// The gaps of a line ([`ParsedText::line_gaps`]).
struct LineGaps {
    /// The space after each word but the last.
    gaps: Vec<i32>,
    style: BlockStyle,
    /// The space between words, of a justified line or not.
    spacing: i32,
    /// What the words and their natural spaces leave of the line.
    free_space: i32,
}

/// What the layout needs besides the words.
pub struct LayoutContext<'a> {
    pub measure: &'a dyn TextMeasure,
    pub hyphenator: &'a Hyphenator,
    pub viewport_width: u16,
}

/// The words of one block (a paragraph, a heading) waiting to be broken into lines.
///
/// Lines are taken from the front as they are laid out, so an interrupted layout keeps exactly
/// the words that have not been emitted yet.
#[derive(Debug, Clone)]
pub struct ParsedText {
    words: VecDeque<Word>,
    /// Size of the window an interrupted windowed layout was working on.
    pending_window_words: usize,
    style: BlockStyle,
    indent_level: u8,
    /// The block's own indent in pixels ([`paperust_doc::Block::indent`]); `None`: the
    /// setting's.
    indent_pixels: Option<u16>,
    indent_applied: bool,
    /// The indent the first line of the block keeps before its first word, until that line is
    /// laid out ([`Typesetting::indent_box`]).
    indent: i32,
    hyphenation: bool,
    /// The pieces of a word wider than a line are not split again at line ends
    /// ([`Self::in_cell`]).
    in_cell: bool,
    /// Right to left, as the source said ([`Direction::Rtl`]).
    rtl: bool,
    /// Left to right, as the source said ([`Direction::Ltr`]): the first strong letter does
    /// not turn the paragraph.
    ltr: bool,
    /// The paragraph level of bidi once the first line is laid out: 1 right to left, 0 left to
    /// right ([`Typesetting::bidi`]).
    level: Option<u8>,
    typesetting: Typesetting,
    /// A line of the block was laid out.
    lines_out: bool,
    /// The words are the last of the block: false in a window of a longer block but the last.
    final_window: bool,
    /// The size step of the block ([`Face::size`]): its spaces and its indent are of that size.
    size: i8,
    /// The notes of the words marked [`NOTE`], by the position of the word, in the order of the
    /// words ([`Self::mark_note`]).
    notes: Vec<(SourcePos, NoteId)>,
    /// The links of the words marked [`LINK_START`] not yet laid out, in their order, the open
    /// one last ([`Self::start_link`]).
    links: VecDeque<LinkTarget>,
    /// The link of the words marked [`LINK`] being laid out: that of the last word marked
    /// [`LINK_START`] laid out.
    link: Option<LinkTarget>,
    /// A link is open: the words added are in the last of `links`; and whether a word is.
    link_open: Option<bool>,
}

impl ParsedText {
    pub fn new(style: BlockStyle, indent_level: u8, hyphenation: bool, rtl: bool) -> Self {
        Self {
            words: VecDeque::new(),
            pending_window_words: 0,
            style,
            indent_level,
            indent_pixels: None,
            indent_applied: false,
            indent: 0,
            hyphenation,
            in_cell: false,
            rtl,
            ltr: false,
            level: None,
            typesetting: Typesetting::CURRENT,
            lines_out: false,
            final_window: true,
            size: 0,
            notes: Vec::new(),
            links: VecDeque::new(),
            link: None,
            link_open: None,
        }
    }

    /// Sets the spaces and the indent at the size step `size` ([`Face::size`]); the words have
    /// their own sizes.
    pub fn with_size(mut self, size: i8) -> Self {
        self.size = size;
        self
    }

    /// The size of [`Self::with_size`].
    pub fn set_size(&mut self, size: i8) {
        self.size = size;
    }

    /// Lays out by these rules ([`Typesetting::CURRENT`] unless set).
    pub fn with_typesetting(mut self, typesetting: Typesetting) -> Self {
        self.typesetting = typesetting;
        self
    }

    /// Indents the first line by `indent` pixels (0: not at all) instead of the setting's
    /// indent; `None` keeps the setting's.
    pub fn with_indent(mut self, indent: Option<u16>) -> Self {
        self.indent_pixels = indent;
        self
    }

    /// The block is a cell of a table, whose column may be narrower than many words: the pieces
    /// a word wider than a line is split into, each as wide as a line takes, are not split again
    /// at the ends of lines, which would leave pieces of pieces ("ин-", then "ци- ди-"); a piece
    /// that no break point makes narrow enough is cut at the last letter that fits, so no word
    /// runs over into the next column.
    pub(crate) fn in_cell(mut self) -> Self {
        self.in_cell = true;
        self
    }

    pub fn set_style(&mut self, style: BlockStyle) {
        self.style = style;
    }

    /// The indent of [`Self::with_indent`], for a first line not laid out yet.
    pub fn set_indent(&mut self, indent: Option<u16>) {
        self.indent_pixels = indent;
    }

    pub fn style(&self) -> BlockStyle {
        self.style
    }

    /// The direction of the block's paragraphs, as the source said: `Auto` takes it from the
    /// first strong letter.
    pub fn set_direction(&mut self, direction: Direction) {
        (self.rtl, self.ltr) = (direction == Direction::Rtl, direction == Direction::Ltr);
    }

    /// Number of words waiting for layout.
    pub fn len(&self) -> usize {
        self.words.len()
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Marks the last word as a reference to the note `note`, which its line carries
    /// ([`LineInfo::notes`]); a word marked before keeps the last note. False without a word.
    pub fn mark_note(&mut self, note: NoteId) -> bool {
        let Some(word) = self.words.back_mut() else { return false };
        let pos = word.pos();
        if word.is_note() {
            self.notes.retain(|(at, _)| *at != pos);
        }
        word.flags |= NOTE;
        self.notes.push((pos, note));
        true
    }

    /// The words added from now on are in a link to `target`, until [`Self::end_link`]. A link
    /// open ends.
    pub fn start_link(&mut self, target: LinkTarget) {
        self.end_link();
        self.links.push_back(target);
        self.link_open = Some(false);
    }

    /// The words added from now on are in no link. A link without words is forgotten.
    pub fn end_link(&mut self) {
        if self.link_open.take() == Some(false) {
            self.links.pop_back();
        }
    }

    /// The open link is a reference to a note ([`paperust_doc::Event::NoteRef`]): its words
    /// waiting here are in no link, and it ends.
    pub fn cancel_link(&mut self) {
        if self.link_open.take().is_none() {
            return;
        }
        self.links.pop_back();
        for word in self.words.iter_mut().rev() {
            let first = word.flags & LINK_START != 0;
            word.flags &= !(LINK | LINK_START);
            if first {
                break;
            }
        }
    }

    /// The word at the end of the queue, in the open link if there is one.
    fn push_word(&mut self, mut word: Word) {
        if let Some(words) = self.link_open.as_mut() {
            word.flags |= if std::mem::replace(words, true) { LINK } else { LINK | LINK_START };
        }
        self.words.push_back(word);
    }

    /// The link of a word marked [`LINK`] being laid out, the words before it laid out.
    fn link_of(&mut self, flags: u16) -> Option<LinkTarget> {
        if flags & LINK_START != 0 {
            self.link = self.links.pop_front();
        }
        if flags & LINK == 0 {
            return None;
        }
        self.link.clone()
    }

    /// The note of the word at `pos` marked [`NOTE`], taken out of the notes.
    fn take_note(&mut self, pos: SourcePos) -> Option<NoteId> {
        let index = self.notes.iter().position(|(at, _)| *at == pos)?;
        Some(self.notes.remove(index).1)
    }

    /// Frees the memory of the word queue while it is empty, as between batches.
    pub fn shrink_to_fit(&mut self) {
        self.words.shrink_to_fit();
    }

    /// Adds a word that starts at `pos` in the source. CJK characters become one word each,
    /// because a line may break between them, each at its own offset from `pos` (saturating).
    /// Returns the position of the last of them, `pos` for a word without them.
    pub fn add_word(&mut self, word: Vec<u8>, style: Style, pos: SourcePos) -> SourcePos {
        self.add_word_in(word, Face::new(style), pos)
    }

    /// Joins the word at `index` (from the start of the block, as [`Self::len`] counted before
    /// it was added) to the word before it, which a run with `glue` continues: no space between
    /// them, no line break, as one word. Nothing for the first word of the block, nor without
    /// [`Typesetting::joined_runs`].
    pub fn join_word(&mut self, index: usize) {
        if index == 0 || !self.typesetting.joined_runs {
            return;
        }
        if let Some(word) = self.words.get_mut(index) {
            word.flags |= JOINED;
        }
    }

    /// [`Self::add_word`] in a face of any size, in small capitals or not.
    pub fn add_word_in(&mut self, word: Vec<u8>, face: Face, pos: SourcePos) -> SourcePos {
        if word.is_empty() {
            return pos;
        }
        if self.typesetting.cjk_breaks {
            return self.add_word_with_breaks(word, face, pos);
        }
        if !Codepoints::new(&word).any(is_cjk) {
            self.push_word(Word::new(word, face, pos));
            return pos;
        }

        let at = |offset: usize| {
            let offset = u32::try_from(offset).unwrap_or(u32::MAX);
            SourcePos::new(pos.spine, pos.byte.saturating_add(offset))
        };
        let mut run = Vec::new();
        let mut run_start = 0;
        let mut codepoints = Codepoints::new(&word);
        loop {
            let offset = word.len() - codepoints.rest().len();
            let Some(cp) = codepoints.next() else { break };
            if is_cjk(cp) {
                if !run.is_empty() {
                    self.push_word(Word::new(std::mem::take(&mut run), face, at(run_start)));
                }
                let mut single = Vec::with_capacity(4);
                push_codepoint(&mut single, cp);
                self.push_word(Word::new(single, face, at(offset)));
            } else {
                if run.is_empty() {
                    run_start = offset;
                }
                push_codepoint(&mut run, cp);
            }
        }
        if !run.is_empty() {
            self.push_word(Word::new(run, face, at(run_start)));
        }
        self.words.back().map_or(pos, Word::pos)
    }

    /// [`Self::add_word`] by [`Typesetting::cjk_breaks`]: a word with ideographic characters
    /// is split at its break opportunities (`paperust_text::linebreak`), each piece at its own
    /// offset and glued to the piece before it.
    fn add_word_with_breaks(&mut self, word: Vec<u8>, face: Face, pos: SourcePos) -> SourcePos {
        if !Codepoints::new(&word).any(linebreak::is_ideographic) {
            self.push_word(Word::new(word, face, pos));
            return pos;
        }
        let at = |offset: usize| {
            let offset = u32::try_from(offset).unwrap_or(u32::MAX);
            SourcePos::new(pos.spine, pos.byte.saturating_add(offset))
        };
        let (mut start, mut previous) = (0, None);
        let mut codepoints = Codepoints::new(&word);
        loop {
            let offset = word.len() - codepoints.rest().len();
            let Some(cp) = codepoints.next() else { break };
            if let Some(before) = previous
                && linebreak::break_between(before, cp)
            {
                let mut piece = Word::new(word[start..offset].to_vec(), face, at(start));
                piece.flags |= if start > 0 { GLUED } else { 0 };
                self.push_word(piece);
                start = offset;
            }
            previous = Some(cp);
        }
        let mut piece = Word::new(word[start..].to_vec(), face, at(start));
        piece.flags |= if start > 0 { GLUED } else { 0 };
        self.push_word(piece);
        at(start)
    }

    /// The paragraph level of bidi: 1 for a right-to-left block, 0 for a left-to-right one
    /// (their `Direction` event), else that of its first strong character (rules P2 and P3),
    /// fixed once its first line is out.
    fn paragraph_level(&self) -> u8 {
        if self.rtl {
            return 1;
        }
        if self.ltr {
            return 0;
        }
        self.level.unwrap_or_else(|| self.words.iter().find_map(|word| bidi::paragraph_level(&word.text)).unwrap_or(0))
    }

    /// The context of every word for bidi ([`Typesetting::bidi`]): what it sees of the words
    /// around it, so that resolving it alone gives the levels of the paragraph. `None` for a
    /// block that needs none: left to right, without a right-to-left character.
    fn bidi_contexts(&self, level: u8) -> Option<Vec<Context>> {
        if !self.typesetting.bidi
            || (level == 0 && !self.words.iter().any(|word| Codepoints::new(&word.text).any(bidi::is_rtl)))
        {
            return None;
        }
        let paragraph = Context::paragraph(level);
        let longest = self.words.iter().map(|word| word.text.len()).max().unwrap_or(0);
        let mut scratch = vec![0; longest];
        let mut contexts = Vec::with_capacity(self.words.len());
        let mut firsts = Vec::with_capacity(self.words.len());
        let (mut strong, mut before) = (paragraph.strong, paragraph.before);
        for (index, word) in self.words.iter().enumerate() {
            // Only the first word of the block's first line starts the paragraph (W1).
            let start = index == 0 && !self.lines_out;
            let context = Context { start, strong, before, after: paragraph.after };
            let summary = bidi::summarize(&word.text, strong, &mut scratch).unwrap_or_default();
            (strong, before) = summary.after(&context);
            contexts.push(context);
            firsts.push(summary.first);
        }
        let mut after = paragraph.after;
        for (context, first) in contexts.iter_mut().zip(firsts).rev() {
            context.after = after;
            after = first.unwrap_or(after);
        }
        Some(contexts)
    }

    /// The width of a word with its context of bidi: the sum of its pieces of one level, each
    /// measured in its direction, the shown hyphen with the last; without a context, the word.
    fn word_width(
        measure: &dyn TextMeasure,
        text: &[u8],
        style: Face,
        hyphen: bool,
        bidi: Option<(u8, &Context)>,
    ) -> i32 {
        let Some((level, context)) = bidi else {
            if hyphen {
                let mut shown = text.to_vec();
                shown.push(b'-');
                return run_width(measure, &shown, style, None);
            }
            return run_width(measure, text, style, None);
        };
        let pieces = bidi_pieces(text, level, context);
        pieces
            .iter()
            .enumerate()
            .map(|(index, &(start, end, piece_level))| {
                let dir = Dir::of_level(piece_level);
                if hyphen && index + 1 == pieces.len() {
                    let mut shown = text[start..end].to_vec();
                    shown.push(b'-');
                    run_width(measure, &shown, style, Some(dir))
                } else {
                    run_width(measure, &text[start..end], style, Some(dir))
                }
            })
            .sum()
    }

    /// Joins the pieces of words that an interrupted layout split at line ends.
    fn rejoin_interrupted_words(&mut self) {
        // Version 2 marked the pieces with a soft hyphen at their end, and so took a word of the
        // content that ends with one for a piece.
        let marked = |word: &Word| !self.typesetting.hyphen_flag && word.text.ends_with(SOFT_HYPHEN);
        let mut index = 0;
        while index < self.words.len() {
            if index + 1 < self.words.len() && (self.words[index].hyphen_after() || marked(&self.words[index])) {
                let Some(next) = self.words.remove(index + 1) else { break };
                let word = &mut self.words[index];
                word.flags |= next.flags & NOTE;
                if !word.hyphen_after() {
                    word.text.truncate(word.text.len() - SOFT_HYPHEN.len());
                }
                word.set_hyphen_after(next.hyphen_after());
                word.text.extend_from_slice(&next.text);
                if index + 1 < self.pending_window_words {
                    self.pending_window_words -= 1;
                }
            } else {
                index += 1;
            }
        }
    }

    /// Breaks the block into lines and hands them to `process_line`, removing their words.
    ///
    /// With `include_last_line` false the last line stays in the block; a parser uses that while
    /// the paragraph may still grow. `should_abort` is polled during the work. Returns false if
    /// the layout was aborted; the words not emitted yet remain and a later call continues.
    pub fn layout_and_extract_lines(
        &mut self,
        context: &LayoutContext,
        process_line: &mut dyn FnMut(TextLine, LineInfo),
        include_last_line: bool,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> bool {
        if self.words.is_empty() {
            return true;
        }
        if should_abort() {
            return false;
        }

        let page_width = i32::from(context.viewport_width);
        let space_width = sized(context.measure, self.size).space_width();

        self.rejoin_interrupted_words();

        // Windows are cut after the rejoin pass, so no split word straddles a window boundary.
        if self.pending_window_words != 0 || self.words.len() > MAX_WORDS_PER_BLOCK {
            return self.layout_in_windows(context, process_line, include_last_line, should_abort);
        }

        // The first line is narrower by the indent box, so its first word is split against it.
        if self.typesetting.indent_box {
            self.apply_indentation(context.measure);
        }
        if (self.hyphenation || self.in_cell) && !self.pre_split_oversized_words(context, page_width, should_abort) {
            return false;
        }

        let level = self.paragraph_level();
        let mut contexts = self.bidi_contexts(level);
        let mut widths = self.calculate_word_widths(context, level, contexts.as_deref());
        let Some(breaks) =
            self.line_breaks(context, page_width, space_width, &mut widths, level, &mut contexts, should_abort)
        else {
            return false;
        };
        if should_abort() {
            return false;
        }

        let line_count = if include_last_line { breaks.len() } else { breaks.len().saturating_sub(1) };
        for index in 0..line_count {
            if should_abort() {
                return false;
            }
            let lines = Lines { breaks: &breaks, widths: &widths, page_width, space_width };
            match &contexts {
                Some(contexts) => self.extract_bidi_line(index, &lines, context.measure, level, contexts, process_line),
                None => self.extract_line(index, &lines, context.measure, process_line),
            }
            if self.typesetting.bidi {
                self.level = Some(level);
            }
        }
        true
    }

    fn layout_in_windows(
        &mut self,
        context: &LayoutContext,
        process_line: &mut dyn FnMut(TextLine, LineInfo),
        include_last_line: bool,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> bool {
        while !self.words.is_empty() {
            if should_abort() {
                return false;
            }

            let window_size = if self.pending_window_words != 0 {
                self.pending_window_words
            } else {
                MAX_WORDS_PER_BLOCK.min(self.words.len())
            };
            let rest = self.words.split_off(window_size.min(self.words.len()));
            let mut window = ParsedText::new(self.style, self.indent_level, self.hyphenation, self.rtl)
                .with_typesetting(self.typesetting)
                .with_indent(self.indent_pixels);
            window.indent_applied = self.indent_applied;
            window.indent = self.indent;
            window.in_cell = self.in_cell;
            window.lines_out = self.lines_out;
            window.ltr = self.ltr;
            window.size = self.size;
            window.level = self.level.or_else(|| self.typesetting.bidi.then(|| self.paragraph_level()));
            window.words = std::mem::replace(&mut self.words, rest);
            window.notes = std::mem::take(&mut self.notes);
            window.links = std::mem::take(&mut self.links);
            window.link = self.link.take();

            // Only the final window honours `include_last_line`; earlier windows must emit their
            // last line, or a line in the middle of the paragraph would be dropped.
            let final_window = self.words.is_empty();
            window.final_window = final_window && self.final_window;
            let include = if final_window { include_last_line } else { true };
            let ok = window.layout_and_extract_lines(context, process_line, include, should_abort);
            self.pending_window_words = if ok { 0 } else { window.words.len() };

            // The indent may not have been consumed if the window was aborted before its first line.
            self.indent_applied = window.indent_applied;
            self.indent = window.indent;
            self.lines_out = window.lines_out;
            self.level = window.level;
            self.notes = std::mem::take(&mut window.notes);
            self.links = std::mem::take(&mut window.links);
            self.link = window.link.take();

            // Take back the words the window did not consume: an abort, or a deferred last line.
            while let Some(word) = window.words.pop_back() {
                self.words.push_front(word);
            }

            if !ok {
                return false;
            }
            // The deferred last line of the final window stays for the caller.
            if final_window {
                return true;
            }
        }
        true
    }

    /// Indents the first line: space before its first word, or em and en spaces in the text of
    /// that word, as version 2 did. The block's own indent replaces the setting's.
    fn apply_indentation(&mut self, measure: &dyn TextMeasure) {
        let own = match self.indent_pixels {
            Some(0) => return,
            None if self.indent_level == 0 => return,
            own => own,
        };
        if self.indent_applied || self.style == BlockStyle::Center {
            return;
        }
        let Some(first) = self.words.front_mut() else { return };
        self.indent_applied = true;
        if self.typesetting.indent_box {
            let measure = sized(measure, self.size);
            let width = own.map_or_else(|| measure.indent_width(self.indent_level), i32::from);
            self.indent = width.max(0);
        } else {
            // Version 2 knew only the setting's spaces.
            first.text.splice(0..0, indent_text(self.indent_level).bytes());
        }
    }

    /// Measures every word without its soft hyphens and stores the stripped text; with bidi
    /// contexts, by its pieces of one level.
    fn calculate_word_widths(&mut self, context: &LayoutContext, level: u8, contexts: Option<&[Context]>) -> Vec<u16> {
        self.apply_indentation(context.measure);
        self.words
            .iter_mut()
            .enumerate()
            .map(|(index, word)| {
                word.text = strip_soft_hyphens(&word.text);
                let bidi = contexts.and_then(|contexts| contexts.get(index)).map(|context| (level, context));
                Self::word_width(context.measure, &word.text, word.face(), false, bidi) as u16
            })
            .collect()
    }

    /// Greedy line breaking: fills each line and, when the next word does not fit, tries to
    /// split it so that its beginning still fits. Returns the index after the last word of each
    /// line, or `None` if aborted. A glued word has no space before it.
    #[allow(clippy::too_many_arguments)]
    fn line_breaks(
        &mut self,
        context: &LayoutContext,
        page_width: i32,
        space_width: i32,
        widths: &mut Vec<u16>,
        level: u8,
        contexts: &mut Option<Vec<Context>>,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> Option<Vec<usize>> {
        let mut breaks = Vec::new();
        // The first line of the block may keep its indent before its first word.
        let mut indent = self.indent;
        // The width of the line so far, with the indent, and its number of words.
        let (mut line_width, mut count) = (indent, 0usize);
        let mut index = 0;
        while index < widths.len() {
            if index.is_multiple_of(200) && should_abort() {
                return None;
            }
            let word_width = i32::from(widths[index]);
            let gap = if self.words[index].tight() { 0 } else { space_width };
            let before = if count == 0 { 0 } else { gap };
            let overflows = line_width + before + word_width > page_width && line_width - indent > 0;
            // A joined word goes to the next line with the words it joins, unless they start
            // the line: then it breaks there, as a word wider than the line does.
            let line_start = breaks.last().copied().unwrap_or(0);
            let mut chain = index;
            while chain > line_start && self.words[chain].joined() {
                chain -= 1;
            }
            if overflows && chain < index && chain > line_start {
                breaks.push(chain);
                indent = 0;
                line_width = widths[chain..=index].iter().map(|width| i32::from(*width)).sum();
                count = index - chain + 1;
                index += 1;
                continue;
            }
            // A line with a word in it.
            if overflows {
                let remaining = page_width - line_width - gap;
                indent = 0;
                if remaining > 0 && self.try_split_word_for_line_end(context, remaining, index, widths, level, contexts)
                {
                    // The first piece ends this line; the rest starts the next one.
                    breaks.push(index + 1);
                    (line_width, count) = (0, 0);
                } else {
                    breaks.push(index);
                    (line_width, count) = (word_width, 1);
                }
            } else {
                line_width += before + word_width;
                count += 1;
            }
            index += 1;
        }
        breaks.push(widths.len());
        Some(breaks)
    }

    /// Splits the word at `index` at the rightmost break point whose first piece, with a hyphen,
    /// fits into `remaining_width`.
    fn try_split_word_for_line_end(
        &mut self,
        context: &LayoutContext,
        remaining_width: i32,
        index: usize,
        widths: &mut Vec<u16>,
        level: u8,
        contexts: &mut Option<Vec<Context>>,
    ) -> bool {
        if !self.hyphenation || self.words[index].flags & PIECE != 0 {
            return false;
        }
        let (word, style) = {
            let word = &self.words[index];
            (word.text.clone(), word.face())
        };
        let whole = contexts.as_ref().and_then(|contexts| contexts.get(index)).copied();
        let bidi = whole.as_ref().map(|context| (level, context));
        let measure = |text: &[u8], hyphen: bool| Self::word_width(context.measure, text, style, hyphen, bidi);
        let breaks = context.hyphenator.break_offsets(&word, false);
        let fitting = rightmost_fit(
            &word,
            breaks.len(),
            |i| measure(&word[..breaks[i].byte_offset], false) <= remaining_width,
            |i| {
                let info = breaks[i];
                let prefix_width = measure(&word[..info.byte_offset], info.inserts_hyphen);
                (prefix_width <= remaining_width).then_some((info, prefix_width))
            },
        );
        let Some((info, mut prefix_width)) = fitting else { return false };
        let prefix = word[..info.byte_offset].to_vec();
        let suffix = word[info.byte_offset..].to_vec();
        let mut suffix_width = measure(&suffix, false);
        if let (Some(whole), Some(contexts)) = (whole, contexts.as_mut()) {
            // The pieces see each other: the prefix the start of the suffix after it, the
            // suffix the end of the prefix before it.
            let mut scratch = vec![0; word.len()];
            let of_prefix = bidi::summarize(&prefix, whole.strong, &mut scratch).unwrap_or_default();
            let (strong, before) = of_prefix.after(&whole);
            let of_suffix = bidi::summarize(&suffix, strong, &mut scratch).unwrap_or_default();
            let prefix_context = Context { after: of_suffix.first.unwrap_or(whole.after), ..whole };
            let suffix_context = Context { start: false, strong, before, after: whole.after };
            prefix_width =
                Self::word_width(context.measure, &prefix, style, info.inserts_hyphen, Some((level, &prefix_context)));
            // The prefix seen with the suffix after it can resolve otherwise than alone, and
            // measure wider: then it does not fit after all.
            if prefix_width > remaining_width {
                return false;
            }
            suffix_width = Self::word_width(context.measure, &suffix, style, false, Some((level, &suffix_context)));
            contexts[index] = prefix_context;
            contexts.insert(index + 1, suffix_context);
        }
        let mut suffix = self.words[index].piece(suffix);
        self.words[index].pass_note(&mut suffix);
        // The hyphen is a flag, not text, so an interrupted layout can join the pieces again.
        self.words[index].text = prefix;
        self.words[index].set_hyphen_after(info.inserts_hyphen);
        self.words.insert(index + 1, suffix);
        widths[index] = prefix_width as u16;
        widths.insert(index + 1, suffix_width as u16);
        true
    }

    /// The gaps of a line: their number for justification (every gap but before attaching
    /// punctuation) and the number of those that are spaces (not glued), the space each gap
    /// gets, and the start of the line.
    fn line_gaps(&self, line: &LineSpan, lines: &Lines, width_sum: i32, rtl: bool) -> LineGaps {
        let words = self.words.iter().take(line.count);
        let attaches: Vec<bool> = words.clone().map(|word| is_attaching_punctuation(&word.text)).collect();
        let glued: Vec<bool> = words.clone().map(Word::glued).collect();
        let joined: Vec<bool> = words.map(Word::joined).collect();
        let stretch = (1..line.count).filter(|index| !attaches[*index] && !joined[*index]).count() as i32;
        let spaces =
            (1..line.count).filter(|index| !attaches[*index] && !glued[*index] && !joined[*index]).count() as i32;
        let spare_space = lines.page_width - line.indent - width_sum;
        let justified = self.style == BlockStyle::Justified && !line.last && stretch >= 1;
        let spacing = if justified { spare_space / stretch } else { lines.space_width };
        // The pixels the division left over, one more to each of that many gaps, spread evenly.
        let leftover = if justified && self.typesetting.spread_leftover { (spare_space % stretch).max(0) } else { 0 };
        let mut gaps_before = 0;
        let mut gaps = Vec::with_capacity(line.count);
        for index in 1..line.count {
            // No gap before attaching punctuation or a joined word, nor before a glued piece
            // unless justified.
            gaps.push(if attaches[index] || joined[index] || (glued[index] && !justified) {
                0
            } else {
                gaps_before += 1;
                spacing + leftover * gaps_before / stretch - leftover * (gaps_before - 1) / stretch
            });
        }
        // The natural spaces of a line that is not justified, and of a justified one.
        let natural = if justified { stretch * spacing } else { spaces * lines.space_width };
        let free_space = (spare_space - natural).max(0);
        // Right-to-left text defaults to right alignment.
        let style = if rtl && self.style == BlockStyle::Left { BlockStyle::Right } else { self.style };
        LineGaps { gaps, style, spacing, free_space }
    }

    /// The span of the line `break_index` among the words of the pass.
    fn line_span(&mut self, break_index: usize, lines: &Lines) -> Option<LineSpan> {
        let line_break = lines.breaks[break_index];
        let last_break = if break_index > 0 { lines.breaks[break_index - 1] } else { 0 };
        let count = line_break - last_break;
        if count == 0 {
            return None;
        }
        // The indent of the first line of the block, once.
        let indent = if break_index == 0 { std::mem::take(&mut self.indent) } else { 0 };
        Some(LineSpan { start: last_break, count, indent, last: break_index == lines.breaks.len() - 1 })
    }

    /// The line's place in its block, for the paginator.
    fn line_info(&mut self, line: &[Word], last: bool) -> LineInfo {
        LineInfo {
            words: line[0].pos()..=line[line.len() - 1].pos(),
            first: !std::mem::replace(&mut self.lines_out, true),
            last: last && self.final_window,
            marks: None,
        }
    }

    /// Positions the words of one line, removes them from the block and emits the line.
    fn extract_line(
        &mut self,
        break_index: usize,
        lines: &Lines,
        measure: &dyn TextMeasure,
        process_line: &mut dyn FnMut(TextLine, LineInfo),
    ) {
        let Some(line) = self.line_span(break_index, lines) else { return };
        let (page_width, word_count, indent) = (lines.page_width, line.count, line.indent);
        let line_widths = &lines.widths[line.start..line.start + word_count];
        let width_sum: i32 = line_widths.iter().map(|width| i32::from(*width)).sum();
        let LineGaps { gaps, style, spacing, free_space, .. } = self.line_gaps(&line, lines, width_sum, self.rtl);
        let gap_after = |index: usize| gaps.get(index).copied().unwrap_or(spacing);

        let words_of_line: Vec<Word> = self.words.drain(..word_count).collect();
        let info = self.line_info(&words_of_line, line.last);

        let mut words = Vec::with_capacity(word_count);
        // The words marked as references, by the index of their last piece shown, and the words
        // in links, by the indexes of their pieces (only those: most lines have none).
        let (mut marked, mut linked) = (Vec::new(), Vec::new());
        if self.rtl {
            let mut x = page_width - indent;
            if style == BlockStyle::Center {
                x -= free_space / 2;
            }
            for (index, word) in words_of_line.into_iter().enumerate() {
                x = (x - i32::from(line_widths[index])).max(0);
                let (face, note) = (word.face(), word.is_note().then(|| word.pos()));
                let (first, link) = (words.len(), word.flags);
                push_shown(&mut words, measure, word.into_shown(), x, face, false, page_width);
                marked.extend(note.map(|pos| (words.len() - 1, pos)));
                if link & (LINK | LINK_START) != 0 {
                    linked.push((first, words.len() - 1, link));
                }
                x -= gap_after(index);
            }
        } else {
            let mut x = indent
                + match style {
                    BlockStyle::Right => free_space,
                    BlockStyle::Center => free_space / 2,
                    BlockStyle::Justified | BlockStyle::Left => 0,
                };
            for (index, word) in words_of_line.into_iter().enumerate() {
                let (face, note) = (word.face(), word.is_note().then(|| word.pos()));
                let (first, link) = (words.len(), word.flags);
                push_shown(&mut words, measure, word.into_shown(), x, face, false, page_width);
                marked.extend(note.map(|pos| (words.len() - 1, pos)));
                if link & (LINK | LINK_START) != 0 {
                    linked.push((first, words.len() - 1, link));
                }
                x += i32::from(line_widths[index]) + gap_after(index);
            }
        }

        let mut info = info;
        info.marks = self.line_marks(marked, linked);
        process_line(TextLine { words, style }, info);
    }

    /// The marks of a line: the notes of the words `marked` (the index of the word shown last of
    /// each, and its position) and the links of the words `linked` (the indexes of the first and
    /// last piece shown of each word of the line in a link, and its flags; the other words are
    /// left out, so that a line without links allocates nothing), the words of one link next to
    /// each other in one run.
    fn line_marks(
        &mut self,
        marked: Vec<(usize, SourcePos)>,
        linked: Vec<(usize, usize, u16)>,
    ) -> Option<Box<LineMarks>> {
        let notes: Vec<_> = marked
            .into_iter()
            .filter_map(|(word, pos)| Some((u16::try_from(word).ok()?, self.take_note(pos)?)))
            .collect();
        let mut links: Vec<(u16, u16, LinkTarget)> = Vec::new();
        for (first, last, flags) in linked {
            let target = self.link_of(flags);
            let (Some(target), Ok(first), Ok(last)) = (target, u16::try_from(first), u16::try_from(last)) else {
                continue;
            };
            // A word of the link before goes on its run if it follows the run's last word.
            match links.last_mut() {
                Some((_, end, _)) if flags & LINK_START == 0 && end.checked_add(1) == Some(first) => *end = last,
                _ => links.push((first, last, target)),
            }
        }
        (!notes.is_empty() || !links.is_empty()).then(|| Box::new(LineMarks { notes, links }))
    }

    /// [`Self::extract_line`] with bidi: each word in its pieces of one level, measured again
    /// in their directions, and the pieces and the spaces between the words reordered (rule
    /// L2) from the start of the line, its right edge in a right-to-left paragraph. The words
    /// of the line stay in the order of the text; their `x` give the order on the line.
    fn extract_bidi_line(
        &mut self,
        break_index: usize,
        lines: &Lines,
        measure: &dyn TextMeasure,
        level: u8,
        contexts: &[Context],
        process_line: &mut dyn FnMut(TextLine, LineInfo),
    ) {
        let Some(line) = self.line_span(break_index, lines) else { return };
        let (page_width, word_count, indent) = (lines.page_width, line.count, line.indent);
        let contexts = &contexts[line.start..line.start + word_count];
        // The pieces of each word: its index, the range of its text, its level, its width.
        let mut pieces: Vec<(usize, usize, usize, u8, i32)> = Vec::with_capacity(word_count);
        let mut word_widths = vec![0; word_count];
        for (index, word) in self.words.iter().take(word_count).enumerate() {
            let of_word = bidi_pieces(&word.text, level, &contexts[index]);
            let last = of_word.len() - 1;
            for (piece, &(start, end, piece_level)) in of_word.iter().enumerate() {
                let dir = Dir::of_level(piece_level);
                let width = if piece == last && word.hyphen_after() {
                    let mut shown = word.text[start..end].to_vec();
                    shown.push(b'-');
                    run_width(measure, &shown, word.face(), Some(dir))
                } else {
                    run_width(measure, &word.text[start..end], word.face(), Some(dir))
                };
                word_widths[index] += width;
                pieces.push((index, start, end, piece_level, width));
            }
        }
        let width_sum: i32 = word_widths.iter().sum();
        let LineGaps { gaps, style, free_space, .. } = self.line_gaps(&line, lines, width_sum, level == 1);

        // The units of the line in the order of the text, with their levels: the pieces, and
        // between two words the space, of the direction around it (rule N1) or the paragraph's;
        // between the pieces of a word broken without a space (glued), the gap is no character
        // and goes with the lower of the pieces around it, so that it stays between them.
        enum Unit {
            Piece(usize),
            Gap(i32),
        }
        let mut units = Vec::with_capacity(pieces.len() + word_count);
        let mut levels = Vec::with_capacity(pieces.len() + word_count);
        for (at, piece) in pieces.iter().enumerate() {
            if at > 0 && pieces[at - 1].0 != piece.0 {
                let index = piece.0;
                let gap_level = if self.words[index].tight() {
                    pieces[at - 1].3.min(piece.3)
                } else {
                    let (left, right) = (contexts[index].before, contexts[index - 1].after);
                    let dir = if left == right { left } else { Dir::of_level(level) };
                    let raise = match (dir, level % 2 == 1) {
                        (Dir::Rtl, false) | (Dir::Ltr, true) => 1,
                        _ => 0,
                    };
                    level + raise
                };
                units.push(Unit::Gap(gaps[index - 1]));
                levels.push(gap_level);
            }
            units.push(Unit::Piece(at));
            levels.push(piece.3);
        }
        bidi::reorder(&mut levels, &mut units);

        let total: i32 = width_sum + gaps.iter().sum::<i32>();
        let mut x = if level == 1 {
            let right = page_width - indent - if style == BlockStyle::Center { free_space / 2 } else { 0 };
            right - total
        } else {
            indent
                + match style {
                    BlockStyle::Right => free_space,
                    BlockStyle::Center => free_space / 2,
                    BlockStyle::Justified | BlockStyle::Left => 0,
                }
        };
        let mut placed: Vec<(usize, i32)> = vec![(0, 0); pieces.len()];
        for unit in &units {
            match *unit {
                Unit::Piece(at) => {
                    placed[at] = (at, x);
                    x += pieces[at].4;
                }
                Unit::Gap(width) => x += width,
            }
        }

        let words_of_line: Vec<Word> = self.words.drain(..word_count).collect();
        let info = self.line_info(&words_of_line, line.last);
        let mut words = Vec::with_capacity(pieces.len());
        let (mut marked, mut linked) = (Vec::new(), Vec::new());
        for (at, &(index, start, end, piece_level, _)) in pieces.iter().enumerate() {
            let word = &words_of_line[index];
            let mut text = word.text[start..end].to_vec();
            let last_piece = pieces.get(at + 1).is_none_or(|next| next.0 != index);
            if last_piece && word.hyphen_after() {
                text.push(b'-');
            }
            let x = placed[at].1.clamp(0, page_width);
            let first = words.len();
            push_shown(&mut words, measure, text, x, word.face(), piece_level % 2 == 1, page_width);
            if last_piece && word.is_note() {
                marked.push((words.len() - 1, word.pos()));
            }
            // The flags of a word for its first piece shown only: one link start.
            let flags = if pieces[..at].last().is_some_and(|before| before.0 == index) {
                word.flags & !LINK_START
            } else {
                word.flags
            };
            if flags & (LINK | LINK_START) != 0 {
                linked.push((first, words.len() - 1, flags & (LINK | LINK_START)));
            }
        }
        let mut info = info;
        info.marks = self.line_marks(marked, linked);
        process_line(TextLine { words, style }, info);
    }

    /// Splits words wider than the page into pieces that fit: at their soft hyphens if they have
    /// any, otherwise at hyphenation points; in a cell, at the last letter that fits when no point
    /// does ([`Self::in_cell`]).
    fn pre_split_oversized_words(
        &mut self,
        context: &LayoutContext,
        page_width: i32,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> bool {
        // Measured as the layout measures the words: in pieces of one direction when the block
        // has bidi. A piece sees the paragraph's direction around it rather than its neighbours,
        // which can only resolve the neutrals at its ends otherwise; the layout measures again
        // and cuts a piece that is still too wide.
        let level = self.paragraph_level();
        let rtl_block = level == 1 || self.words.iter().any(|word| Codepoints::new(&word.text).any(bidi::is_rtl));
        let around = Context { start: false, ..Context::paragraph(level) };
        let bidi = (self.typesetting.bidi && rtl_block).then_some((level, &around));
        let fits =
            |text: &[u8], style: Face, width: i32| Self::word_width(context.measure, text, style, false, bidi) <= width;
        // The first piece of the first word goes on the first line, after the indent box.
        let first_width = page_width - self.indent;
        let width_of = |index: usize, pieces: usize| if index == 0 && pieces == 0 { first_width } else { page_width };
        // In a cell, a piece no break point makes narrow enough is cut at the last letter that
        // fits: a column may be narrower than the widest piece of a word ([`Self::in_cell`]).
        let in_cell = self.in_cell;
        let cut = |rest: &[u8], fragments: &mut Vec<Vec<u8>>, index: usize, style: Face| {
            let mut start = 0;
            while start < rest.len() {
                let width = width_of(index, fragments.len());
                let tail = &rest[start..];
                if !in_cell || fits(tail, style, width) {
                    fragments.push(tail.to_vec());
                    return;
                }
                let ends: Vec<usize> = (1..tail.len()).filter(|&end| tail[end] & 0xC0 != 0x80).collect();
                let end = rightmost_fit(
                    tail,
                    ends.len(),
                    |i| fits(&tail[..ends[i]], style, width),
                    |i| fits(&tail[..ends[i]], style, width).then_some(ends[i]),
                )
                .or_else(|| ends.first().copied())
                .unwrap_or(tail.len());
                fragments.push(tail[..end].to_vec());
                start += end;
            }
        };
        let mut index = 0;
        let mut visited = 0usize;
        while index < self.words.len() {
            visited += 1;
            if visited.is_multiple_of(50) && should_abort() {
                return false;
            }

            let (word, style) = {
                let word = &self.words[index];
                (word.text.clone(), word.face())
            };
            if fits(&strip_soft_hyphens(&word), style, width_of(index, 0)) {
                index += 1;
                continue;
            }

            let mut fragments: Vec<Vec<u8>> = Vec::new();
            if soft_hyphen_positions(&word).is_empty() {
                // Patterns need the whole word, so the break points are computed once. (A cell
                // without hyphenation cuts its words at letters only.)
                let breaks = if self.hyphenation { context.hyphenator.break_offsets(&word, true) } else { Vec::new() };
                if !breaks.is_empty() {
                    let mut start = 0;
                    loop {
                        let remaining = &word[start..];
                        let width = width_of(index, fragments.len());
                        if fits(remaining, style, width) {
                            fragments.push(remaining.to_vec());
                            break;
                        }
                        // The rightmost break whose piece, with its hyphen, fits.
                        let ahead = &breaks[breaks.partition_point(|info| info.byte_offset <= start)..];
                        let best = rightmost_fit(
                            &word,
                            ahead.len(),
                            |i| fits(&word[start..ahead[i].byte_offset], style, width),
                            |i| {
                                let info = ahead[i];
                                let mut piece = word[start..info.byte_offset].to_vec();
                                if info.inserts_hyphen {
                                    piece.push(b'-');
                                }
                                fits(&piece, style, width).then_some((piece, info.byte_offset))
                            },
                        );
                        let Some((piece, offset)) = best else {
                            cut(remaining, &mut fragments, index, style);
                            break;
                        };
                        fragments.push(piece);
                        start = offset;
                    }
                } else {
                    cut(&word, &mut fragments, index, style);
                }
            } else {
                let mut remaining = word.clone();
                // The limit guards against a split that makes no progress.
                for _ in 0..100 {
                    let width = width_of(index, fragments.len());
                    if fits(&strip_soft_hyphens(&remaining), style, width) {
                        fragments.push(remaining);
                        break;
                    }
                    let prefix_at = |position: usize| {
                        let mut prefix = strip_soft_hyphens(&remaining[..position]);
                        prefix.push(b'-');
                        prefix
                    };
                    let positions = soft_hyphen_positions(&remaining);
                    let best = rightmost_fit(
                        &remaining,
                        positions.len(),
                        |i| fits(&strip_soft_hyphens(&remaining[..positions[i]]), style, width),
                        |i| fits(&prefix_at(positions[i]), style, width).then_some(positions[i]),
                    );
                    let Some(position) = best else {
                        fragments.push(remaining);
                        break;
                    };
                    fragments.push(prefix_at(position));
                    // The rest keeps its soft hyphens for further splitting.
                    let suffix = remaining[position + 2..].to_vec();
                    if suffix.is_empty() {
                        break;
                    }
                    remaining = suffix;
                }
            }

            if fragments.is_empty() {
                index += 1;
                continue;
            }
            let count = fragments.len();
            let mut fragments = fragments.into_iter();
            if let Some(first) = fragments.next() {
                self.words[index].text = first;
            }
            let piece_flag = if self.in_cell && count > 1 { PIECE } else { 0 };
            self.words[index].flags |= piece_flag;
            for (offset, text) in fragments.enumerate() {
                let mut piece = self.words[index].piece(text);
                piece.flags |= piece_flag;
                if offset + 2 == count {
                    self.words[index].pass_note(&mut piece);
                }
                self.words.insert(index + 1 + offset, piece);
            }
            index += count;
        }
        true
    }
}

/// The width of a word or a piece of one in its face: at its size, in small capitals by runs
/// of their sizes. `dir`: measured as a run of that direction ([`TextMeasure::run_width`]), or
/// as a word ([`TextMeasure::text_width`]).
pub(crate) fn run_width(measure: &dyn TextMeasure, text: &[u8], face: Face, dir: Option<Dir>) -> i32 {
    let at_size = sized(measure, face.size);
    let width = |measure: &dyn TextMeasure, text: &[u8]| match dir {
        Some(dir) => measure.run_width(text, face.style, dir),
        None => measure.text_width(text, face.style),
    };
    if !face.small_caps || dir == Some(Dir::Rtl) {
        return width(at_size, text);
    }
    let smaller = sized(measure, measure.size_step(face.size, SMALL_CAPS_PERCENT));
    let mut total = 0;
    small_caps_runs(text, |run, lower| total += width(if lower { smaller } else { at_size }, run));
    total
}

/// Puts a word, or a piece of one, on a line at `x` (at most `page_width`) as it is drawn: in
/// its face, and in small capitals as a run of capitals and lowercase letters made capitals
/// after another, each at its size (a piece drawn right to left as it is).
fn push_shown(
    words: &mut Vec<LineWord>,
    measure: &dyn TextMeasure,
    text: Vec<u8>,
    x: i32,
    face: Face,
    rtl: bool,
    page_width: i32,
) {
    let (style, baseline) = (face.style, face.baseline);
    if !face.small_caps || rtl {
        let x = x.clamp(0, page_width) as u16;
        words.push(LineWord { text, x, style, rtl, size: face.size, baseline });
        return;
    }
    let smaller = measure.size_step(face.size, SMALL_CAPS_PERCENT);
    let mut x = x;
    small_caps_runs(&text, |run, lower| {
        let size = if lower { smaller } else { face.size };
        let left = x.clamp(0, page_width) as u16;
        words.push(LineWord { text: run.to_vec(), x: left, style, rtl: false, size, baseline });
        x += sized(measure, size).text_width(run, style);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The references to notes cost a line one pointer: 8 bytes more than the 24 of before
    /// notes, on 64-bit targets.
    #[test]
    fn a_line_takes_one_pointer_for_its_notes() {
        let pointer = std::mem::size_of::<usize>();
        assert_eq!(std::mem::size_of::<LineInfo>(), 24usize.next_multiple_of(pointer) + pointer);
    }

    /// A word keeps its face, flags and position in 32 bytes.
    #[test]
    fn words_keep_their_faces_in_32_bytes() {
        assert_eq!(std::mem::size_of::<Word>(), 32);
        for style in [Style::Regular, Style::Bold, Style::Italic, Style::BoldItalic] {
            for size in -8..=7 {
                for baseline in [Baseline::Normal, Baseline::Super, Baseline::Sub] {
                    let face = Face { style, size, small_caps: size % 2 == 0, baseline };
                    let mut word = Word::new(b"w".to_vec(), face, SourcePos::new(1, 2));
                    word.flags |= JOINED | HYPHEN_AFTER;
                    assert_eq!(word.face(), face);
                    assert!(word.joined() && word.hyphen_after() && !word.glued());
                }
            }
        }
    }

    /// Shaped widths can shrink as a piece grows: "سلا" is narrower than "سل". The search then
    /// tries every candidate, as C++ does, instead of stopping where the bound first fails.
    #[test]
    fn shaped_words_try_every_break() {
        // Candidates 1 and 2 fail the bound, 3 passes it again and fits.
        let bound = |i: usize| i == 0 || i == 3;
        let exact = |i: usize| (i == 0 || i == 3).then_some(i);
        assert_eq!(rightmost_fit("سلاسلا".as_bytes(), 4, bound, exact), Some(3));
        assert_eq!(rightmost_fit("กิกิกิ".as_bytes(), 4, bound, exact), Some(3));
        assert_eq!(rightmost_fit(b"latin", 4, bound, exact), Some(0));
    }

    /// Every byte is 10 pixels wide; a space is 10 pixels.
    struct FixedMeasure;

    impl TextMeasure for FixedMeasure {
        fn text_width(&self, text: &[u8], _style: Style) -> i32 {
            Codepoints::new(text).count() as i32 * 10
        }

        fn space_width(&self) -> i32 {
            10
        }

        fn line_height(&self) -> i32 {
            20
        }

        fn indent_width(&self, level: u8) -> i32 {
            indent_text(level).chars().count() as i32 * 10
        }
    }

    fn layout(block: &mut ParsedText, width: u16, hyphenator: &Hyphenator, include_last: bool) -> Vec<TextLine> {
        layout_with_spans(block, width, hyphenator, include_last).into_iter().map(|(line, _)| line).collect()
    }

    /// The lines with the positions of their first and last words.
    fn layout_with_spans(
        block: &mut ParsedText,
        width: u16,
        hyphenator: &Hyphenator,
        include_last: bool,
    ) -> Vec<(TextLine, RangeInclusive<SourcePos>)> {
        let context = LayoutContext { measure: &FixedMeasure, hyphenator, viewport_width: width };
        let mut lines = Vec::new();
        assert!(block.layout_and_extract_lines(
            &context,
            &mut |line, info| lines.push((line, info.words)),
            include_last,
            &mut || false
        ));
        lines
    }

    /// A block of the words of `words`, each at its byte offset in spine 0.
    fn block(style: BlockStyle, words: &str) -> ParsedText {
        let mut block = ParsedText::new(style, 0, true, false);
        let mut offset = 0;
        for word in words.split(' ') {
            if !word.is_empty() {
                block.add_word(word.as_bytes().to_vec(), Style::Regular, SourcePos::new(0, offset as u32));
            }
            offset += word.len() + 1;
        }
        block
    }

    fn texts(lines: &[TextLine]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.words
                    .iter()
                    .map(|word| String::from_utf8_lossy(&word.text).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    #[test]
    fn fills_lines_greedily() {
        let mut block = block(BlockStyle::Left, "aaa bbb ccc ddd");
        // 80 px: "aaa bbb" is 70 px, a third word does not fit.
        let lines = layout(&mut block, 80, &Hyphenator::new(), true);
        assert_eq!(texts(&lines), ["aaa bbb", "ccc ddd"]);
        assert_eq!(lines[0].words.iter().map(|word| word.x).collect::<Vec<_>>(), [0, 40]);
        assert!(block.is_empty());
    }

    #[test]
    fn justifies_all_but_the_last_line() {
        let mut block = block(BlockStyle::Justified, "aaa bbb ccc ddd");
        let lines = layout(&mut block, 100, &Hyphenator::new(), true);
        // First line: 60 px of words, one gap gets the remaining 40 px.
        assert_eq!(lines[0].words.iter().map(|word| word.x).collect::<Vec<_>>(), [0, 70]);
        assert_eq!(lines[1].words.iter().map(|word| word.x).collect::<Vec<_>>(), [0, 40]);
    }

    /// The pixels left over when the spare width is divided among the gaps go one each to that
    /// many gaps, spread along the line, so that the last word ends at the edge.
    #[test]
    fn justified_lines_spread_the_leftover_pixels() {
        let positions = |typesetting, width| {
            let mut block = block(BlockStyle::Justified, "a b c d e").with_typesetting(typesetting);
            layout(&mut block, width, &Hyphenator::new(), true)[0].words.iter().map(|word| word.x).collect::<Vec<_>>()
        };
        // 73 px: "a b c d" is 40 px of words, 33 px for three gaps: 11 each, nothing left over.
        assert_eq!(positions(Typesetting::CURRENT, 73), [0, 21, 42, 63]);
        // 75 px: 35 px for three gaps, 11 each and 2 left over, for the second and the third.
        assert_eq!(positions(Typesetting::CURRENT, 75), [0, 21, 43, 65]);
        // Version 2 dropped them: the last word ends 2 px short of the edge.
        assert_eq!(positions(RULES_OFF, 75), [0, 21, 42, 63]);
    }

    #[test]
    fn centres_and_right_aligns() {
        let mut centred = block(BlockStyle::Center, "aaa");
        assert_eq!(layout(&mut centred, 100, &Hyphenator::new(), true)[0].words[0].x, 35);
        let mut right = block(BlockStyle::Right, "aaa");
        assert_eq!(layout(&mut right, 100, &Hyphenator::new(), true)[0].words[0].x, 70);
    }

    #[test]
    fn punctuation_attaches_without_a_gap() {
        let mut block = block(BlockStyle::Left, "aaa , bbb");
        let lines = layout(&mut block, 200, &Hyphenator::new(), true);
        assert_eq!(lines[0].words.iter().map(|word| word.x).collect::<Vec<_>>(), [0, 30, 50]);
    }

    /// Advance-sum widths with a varying advance per letter, counting the measurements.
    struct CountingMeasure(std::cell::Cell<usize>);

    impl TextMeasure for CountingMeasure {
        fn text_width(&self, text: &[u8], _style: Style) -> i32 {
            self.0.set(self.0.get() + 1);
            Codepoints::new(text).map(|cp| 6 + (cp % 7) as i32).sum()
        }

        fn space_width(&self) -> i32 {
            5
        }

        fn line_height(&self) -> i32 {
            20
        }

        fn indent_width(&self, level: u8) -> i32 {
            i32::from(level) * 5
        }
    }

    /// The pieces a plain right-to-left scan over every break gives, as the C++ layout does.
    fn linear_pieces(word: &[u8], width: i32, hyphenator: &Hyphenator) -> Vec<Vec<u8>> {
        let measure = CountingMeasure(std::cell::Cell::new(0));
        let breaks = hyphenator.break_offsets(word, true);
        let (mut pieces, mut start) = (Vec::new(), 0);
        loop {
            if measure.text_width(&word[start..], Style::Regular) <= width {
                pieces.push(word[start..].to_vec());
                return pieces;
            }
            let best = breaks.iter().rev().filter(|info| info.byte_offset > start).find_map(|info| {
                let mut piece = word[start..info.byte_offset].to_vec();
                if info.inserts_hyphen {
                    piece.push(b'-');
                }
                (measure.text_width(&piece, Style::Regular) <= width).then_some((piece, info.byte_offset))
            });
            let Some((piece, offset)) = best else {
                pieces.push(word[start..].to_vec());
                return pieces;
            };
            pieces.push(piece);
            start = offset;
        }
    }

    #[test]
    fn long_words_split_as_a_full_scan_does_with_few_measurements() {
        let measure = CountingMeasure(std::cell::Cell::new(0));
        let words: [&[u8]; 4] = [
            &[b'a'; 200],
            "экзерцитатионем-нецесситатибусъ-репрехендеритвольуптатибус".as_bytes(),
            b"exercitationem-necessitatibusque-reprehenderitvoluptatibus",
            "ааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааааа".as_bytes(),
        ];
        for language in ["en", "ru"] {
            let hyphenator = Hyphenator::for_language(language);
            for word in words {
                for width in [60, 97, 150, 233] {
                    let mut block = ParsedText::new(BlockStyle::Left, 0, true, false);
                    block.add_word(word.to_vec(), Style::Regular, SourcePos::START);
                    let context = LayoutContext { measure: &measure, hyphenator: &hyphenator, viewport_width: width };
                    measure.0.set(0);
                    let mut lines = Vec::new();
                    assert!(block.layout_and_extract_lines(
                        &context,
                        &mut |line, _| lines.push(line),
                        true,
                        &mut || false
                    ));
                    let measured = measure.0.get();
                    let got: Vec<Vec<u8>> =
                        lines.iter().flat_map(|line| line.words.iter().map(|word| word.text.clone())).collect();
                    let expected = linear_pieces(word, i32::from(width), &hyphenator);
                    assert_eq!(got, expected, "{language}, width {width}: {}", String::from_utf8_lossy(word));
                    // A full scan measures every candidate of every piece: thousands for 200 letters.
                    assert!(measured <= 40 * lines.len() + 40, "{measured} measurements for {} lines", lines.len());
                }
            }
        }
    }

    #[test]
    fn hyphenates_at_the_line_end() {
        let mut block = block(BlockStyle::Left, "the hyphenation");
        // 110 px: "the" (30) + space + "hyphen-" (70) fits; the whole word does not.
        let lines = layout_with_spans(&mut block, 110, &Hyphenator::for_language("en"), true);
        let (spans, lines): (Vec<_>, Vec<_>) = lines.into_iter().map(|(line, span)| (span, line)).unzip();
        assert_eq!(texts(&lines), ["the hyphen-", "ation"]);
        // Both pieces are at the position of the second word.
        let at = |byte| SourcePos::new(0, byte);
        assert_eq!(spans, [at(0)..=at(4), at(4)..=at(4)]);
    }

    #[test]
    fn splits_words_wider_than_the_page() {
        let mut block = block(BlockStyle::Left, "abcdefghijklmnop");
        let lines = layout(&mut block, 60, &Hyphenator::new(), true);
        // Without patterns the fallback breaks anywhere; each piece with its hyphen fits 60 px.
        assert_eq!(texts(&lines), ["abcde-", "fghij-", "klmnop"]);
    }

    #[test]
    fn keeps_the_last_line_when_asked() {
        let mut block = block(BlockStyle::Left, "aaa bbb ccc");
        let lines = layout(&mut block, 80, &Hyphenator::new(), false);
        assert_eq!(texts(&lines), ["aaa bbb"]);
        assert_eq!(block.len(), 1);
    }

    #[test]
    fn interrupted_layout_rejoins_split_words() {
        let hyphenator = Hyphenator::for_language("en");
        let context = LayoutContext { measure: &FixedMeasure, hyphenator: &hyphenator, viewport_width: 110 };
        let mut block = block(BlockStyle::Left, "the hyphenation");
        let mut lines = Vec::new();
        let mut polls = 0;
        // Abort after the breaks are computed, before any line is extracted.
        let finished = block.layout_and_extract_lines(&context, &mut |line, _| lines.push(line), true, &mut || {
            polls += 1;
            polls > 2
        });
        assert!(!finished);
        assert!(lines.is_empty());
        let lines = layout(&mut block, 110, &hyphenator, true);
        assert_eq!(texts(&lines), ["the hyphen-", "ation"]);
    }

    /// A soft hyphen at the end of a word of the content is a character of that word, not the
    /// mark of a split: the word stays apart from the next.
    #[test]
    fn a_trailing_soft_hyphen_of_the_content_joins_no_words() {
        let mut current = block(BlockStyle::Left, "aaa\u{AD} bbb");
        let lines = layout(&mut current, 200, &Hyphenator::new(), true);
        assert_eq!(texts(&lines), ["aaa bbb"]);
        // Version 2 took it for the mark of a split word.
        let mut old = block(BlockStyle::Left, "aaa\u{AD} bbb").with_typesetting(RULES_OFF);
        let lines = layout(&mut old, 200, &Hyphenator::new(), true);
        assert_eq!(texts(&lines), ["aaabbb"]);
    }

    #[test]
    fn cjk_characters_are_separate_words_at_their_own_positions() {
        // Version 3: every CJK character a word with a space before it (`cjk_breaks` off).
        let mut block = ParsedText::new(BlockStyle::Left, 0, true, false).with_typesetting(Typesetting::VERSION_3);
        block.add_word("ab中文c".as_bytes().to_vec(), Style::Regular, SourcePos::new(2, 100));
        assert_eq!(block.len(), 4);
        let spans: Vec<_> = layout_with_spans(&mut block, 20, &Hyphenator::new(), true)
            .into_iter()
            .map(|(line, span)| (texts(std::slice::from_ref(&line)).remove(0), span))
            .collect();
        let at = |byte| SourcePos::new(2, byte);
        assert_eq!(
            spans,
            [
                ("ab".to_string(), at(100)..=at(100)),
                ("中".to_string(), at(102)..=at(102)),
                ("文".to_string(), at(105)..=at(105)),
                ("c".to_string(), at(108)..=at(108)),
            ]
        );
        // Offsets saturate.
        let mut block = ParsedText::new(BlockStyle::Left, 0, true, false).with_typesetting(Typesetting::VERSION_3);
        block.add_word("中文".as_bytes().to_vec(), Style::Regular, SourcePos::new(0, u32::MAX - 1));
        let last = layout_with_spans(&mut block, 10, &Hyphenator::new(), true).pop().unwrap().1;
        assert_eq!(last, SourcePos::new(0, u32::MAX)..=SourcePos::new(0, u32::MAX));
    }

    #[test]
    fn a_word_takes_no_more_room_with_its_position() {
        // The text, the position and the style: four words of the target on a 32-bit chip and
        // on a 64-bit host alike.
        assert!(std::mem::size_of::<Word>() <= 4 * std::mem::size_of::<usize>());
    }

    #[test]
    fn pieces_of_a_word_wider_than_the_line_keep_its_position() {
        let mut block = block(BlockStyle::Left, "ab abcdefghijklmnop");
        let spans: Vec<_> =
            layout_with_spans(&mut block, 60, &Hyphenator::new(), true).into_iter().map(|(_, span)| span).collect();
        let at = |byte| SourcePos::new(0, byte);
        assert_eq!(spans, [at(0)..=at(0), at(3)..=at(3), at(3)..=at(3), at(3)..=at(3)]);
    }

    #[test]
    fn long_blocks_are_laid_out_in_windows() {
        let text = "aaa ".repeat(MAX_WORDS_PER_BLOCK + 300);
        let mut windowed = block(BlockStyle::Justified, &text);
        let lines = layout(&mut windowed, 150, &Hyphenator::new(), true);
        assert_eq!(lines.iter().map(|line| line.words.len()).sum::<usize>(), MAX_WORDS_PER_BLOCK + 300);
        assert!(windowed.is_empty());
    }

    #[test]
    fn indents_the_first_line_once() {
        let mut block = ParsedText::new(BlockStyle::Left, 2, true, false);
        for word in ["aaa", "bbb", "ccc"] {
            block.add_word(word.as_bytes().to_vec(), Style::Regular, SourcePos::START);
        }
        let lines = layout(&mut block, 80, &Hyphenator::new(), true);
        // 10 px of indent, then the words: "bbb" fits after "aaa", not "ccc".
        assert_eq!(texts(&lines), ["aaa bbb", "ccc"]);
        assert_eq!(lines[0].words.iter().map(|word| word.x).collect::<Vec<_>>(), [10, 50]);
        assert_eq!(lines[1].words[0].x, 0);
        // Version 2 put an em space into the first word.
        let mut block = ParsedText::new(BlockStyle::Left, 2, true, false).with_typesetting(RULES_OFF);
        for word in ["aaa", "bbb", "ccc"] {
            block.add_word(word.as_bytes().to_vec(), Style::Regular, SourcePos::START);
        }
        let lines = layout(&mut block, 80, &Hyphenator::new(), true);
        assert_eq!(lines[0].words[0].text, "\u{2003}aaa".as_bytes());
        assert_eq!(lines[0].words.iter().map(|word| word.x).collect::<Vec<_>>(), [0, 50]);
        assert_eq!(lines[1].words[0].text, b"ccc");
    }

    /// A word wider than the line, first in its block, is split so that its first piece fits
    /// after the indent.
    #[test]
    fn the_first_piece_of_a_long_first_word_fits_after_the_indent() {
        let lay_out = |typesetting| {
            let mut block = ParsedText::new(BlockStyle::Left, 2, true, false).with_typesetting(typesetting);
            block.add_word(b"abcdefghijklmnop".to_vec(), Style::Regular, SourcePos::START);
            layout(&mut block, 80, &Hyphenator::new(), true)
        };
        let lines = lay_out(Typesetting::CURRENT);
        assert_eq!(texts(&lines), ["abcdef-", "ghijklm-", "nop"]);
        assert_eq!(lines[0].words[0].x, 10);
        // Version 2 split it against the whole line, the indent spaces added after.
        assert_eq!(texts(&lay_out(RULES_OFF))[0], "\u{2003}abcdefg-");
    }

    /// A right-to-left line keeps its indent on the right, where it starts.
    #[test]
    fn right_to_left_lines_indent_on_the_right() {
        let mut block = ParsedText::new(BlockStyle::Justified, 2, true, true);
        for word in ["אאא", "בבב", "גגג"] {
            block.add_word(word.as_bytes().to_vec(), Style::Regular, SourcePos::START);
        }
        let lines = layout(&mut block, 80, &Hyphenator::new(), true);
        // The first word ends 10 px from the right edge, the gap takes the rest of the line.
        assert_eq!(lines[0].words.iter().map(|word| word.x).collect::<Vec<_>>(), [40, 0]);
    }

    /// A block with one new rule of version 4 on.
    fn block_with(style: BlockStyle, rtl: bool, words: &str, typesetting: Typesetting) -> ParsedText {
        let mut block = ParsedText::new(style, 0, true, rtl).with_typesetting(typesetting);
        let mut offset = 0;
        for word in words.split(' ') {
            if !word.is_empty() {
                block.add_word(word.as_bytes().to_vec(), Style::Regular, SourcePos::new(0, offset as u32));
            }
            offset += word.len() + 1;
        }
        block
    }

    /// The words of each line with their places and directions.
    fn placed(lines: &[TextLine]) -> Vec<Vec<(String, u16, bool)>> {
        let word = |word: &LineWord| (String::from_utf8_lossy(&word.text).into_owned(), word.x, word.rtl);
        lines.iter().map(|line| line.words.iter().map(word).collect()).collect()
    }

    const CJK: Typesetting = Typesetting { cjk_breaks: true, ..Typesetting::VERSION_3 };

    /// Every rule off: the line breaking of layout version 2.
    const RULES_OFF: Typesetting = Typesetting {
        hyphen_flag: false,
        spread_leftover: false,
        indent_box: false,
        widows_orphans: false,
        keep_with_next: false,
        ..Typesetting::VERSION_3
    };
    const BIDI: Typesetting = Typesetting { bidi: true, ..Typesetting::VERSION_3 };

    /// CJK text breaks at its opportunities, glued: no line starts with a full stop or a small
    /// kana, none ends with an opening bracket, and the pieces have no space between them.
    #[test]
    fn cjk_breaks_follow_kinsoku_and_glue_the_pieces() {
        let mut block = block_with(BlockStyle::Left, false, "日本語の文章です。これは「本」ちょっと", CJK);
        let lines = layout(&mut block, 90, &Hyphenator::new(), true);
        assert_eq!(texts(&lines), ["日 本 語 の 文 章 で す。", "こ れ は 「本」 ちょっ", "と"]);
        // Glued: each piece right after the one before.
        let xs: Vec<u16> = lines[0].words.iter().map(|word| word.x).collect();
        assert_eq!(xs, [0, 10, 20, 30, 40, 50, 60, 70]);
        // A justified line stretches the gaps between the pieces.
        let mut block = block_with(BlockStyle::Justified, false, "日本語の文章です。これ", CJK);
        let lines = layout(&mut block, 95, &Hyphenator::new(), true);
        assert_eq!(lines[0].words.last().map(|word| word.x), Some(95 - 20));
        // Off, every character is a word with a space before it.
        let mut block = block_with(BlockStyle::Left, false, "日本。", Typesetting::VERSION_3);
        let lines = layout(&mut block, 200, &Hyphenator::new(), true);
        assert_eq!(placed(&lines), [[("日".into(), 0, false), ("本".into(), 20, false), ("。".into(), 40, false)]]);
    }

    /// Latin words and numbers in a right-to-left line read from the left, in their places.
    #[test]
    fn bidi_reorders_mixed_lines() {
        let layout_rtl = |words: &str, rtl: bool| {
            let mut block = block_with(BlockStyle::Left, rtl, words, BIDI);
            placed(&layout(&mut block, 300, &Hyphenator::new(), true))
        };
        // The paragraph is right to left by its first strong character.
        assert_eq!(
            layout_rtl("אבג hello world דהו", false),
            [[
                ("אבג".into(), 270, true),
                ("hello".into(), 150, false),
                ("world".into(), 210, false),
                ("דהו".into(), 110, true)
            ]]
        );
        // A period after Latin at the end of a right-to-left line is drawn on its left: the word
        // is drawn in two pieces.
        assert_eq!(
            layout_rtl("אבג world.", false),
            [[("אבג".into(), 270, true), ("world".into(), 210, false), (".".into(), 200, true)]]
        );
        // Numbers apart read from the right.
        assert_eq!(
            layout_rtl("אבג 1 2", false),
            [[("אבג".into(), 270, true), ("1".into(), 250, false), ("2".into(), 230, false)]]
        );
        // A left-to-right paragraph with a Hebrew phrase in it.
        assert_eq!(
            layout_rtl("He said אבג, דהו ok", false),
            [[
                ("He".into(), 0, false),
                ("said".into(), 30, false),
                ("אבג,".into(), 120, true),
                ("דהו".into(), 80, true),
                ("ok".into(), 170, false),
            ]]
        );
        // A right-to-left paragraph of Latin words keeps them in order, from the right.
        assert_eq!(layout_rtl("ab cd", true), [[("ab".into(), 250, false), ("cd".into(), 280, false)]]);
        // Off: the words from the right in their order.
        let mut block = block_with(BlockStyle::Left, true, "ab cd", Typesetting::VERSION_3);
        let lines = layout(&mut block, 300, &Hyphenator::new(), true);
        assert_eq!(placed(&lines), [[("ab".into(), 280, false), ("cd".into(), 250, false)]]);
    }

    /// A source's left to right holds against a first strong letter of Hebrew; `Auto` follows
    /// the letter again.
    #[test]
    fn an_explicit_left_to_right_holds() {
        let mut block = block_with(BlockStyle::Left, false, "אבג hello", BIDI);
        block.set_direction(Direction::Ltr);
        let lines = layout(&mut block, 300, &Hyphenator::new(), true);
        assert_eq!(placed(&lines), [[("אבג".into(), 0, true), ("hello".into(), 40, false)]]);
        let mut block = block_with(BlockStyle::Left, false, "אבג hello", BIDI);
        block.set_direction(Direction::Auto);
        let lines = layout(&mut block, 300, &Hyphenator::new(), true);
        assert_eq!(placed(&lines), [[("אבג".into(), 270, true), ("hello".into(), 210, false)]]);
    }

    /// The gap between the pieces of a word broken without a space stays between them: in a
    /// right-to-left line a number and the ideograph after it (fullwidth digits, and a percent
    /// sign, held together) read from the left, glued, as a number alone would.
    #[test]
    fn glued_pieces_keep_their_gap_between_them() {
        let both = Typesetting { bidi: true, cjk_breaks: true, ..Typesetting::VERSION_3 };
        for rtl in [true, false] {
            for (text, pieces) in
                [("１２月", &["１２", "月"][..]), ("５０％増", &["５０％", "増"]), ("日１２月", &["日", "１２", "月"])]
            {
                let mut block = block_with(BlockStyle::Left, rtl, text, both);
                let lines = layout(&mut block, 300, &Hyphenator::new(), true);
                let start = if rtl { 300 - 10 * text.chars().count() as u16 } else { 0 };
                let mut x = start;
                let expected: Vec<(String, u16, bool)> = pieces
                    .iter()
                    .map(|piece| {
                        let placed = (piece.to_string(), x, false);
                        x += 10 * piece.chars().count() as u16;
                        placed
                    })
                    .collect();
                assert_eq!(placed(&lines), [expected], "{text} {rtl}");
            }
        }
    }

    /// A justified right-to-left line with Latin in it still ends at both edges.
    #[test]
    fn bidi_justifies_from_edge_to_edge() {
        let mut block = block_with(BlockStyle::Justified, true, "אבג hello דהו world זחט", BIDI);
        let lines = layout(&mut block, 150, &Hyphenator::new(), true);
        let first = &lines[0].words;
        let right =
            first.iter().map(|word| i32::from(word.x) + 10 * word.text.len() as i32 / if word.rtl { 2 } else { 1 });
        assert_eq!(first.iter().map(|word| word.x).min(), Some(0));
        assert_eq!(right.max(), Some(150));
    }
}
