//! Line breaking of one block of text.

use std::collections::VecDeque;
use std::ops::RangeInclusive;

use paperust_doc::SourcePos;
use paperust_fonts::Style;
use paperust_hyphen::Hyphenator;
use paperust_text::{Codepoints, Scripts};

use crate::config::Typesetting;
use crate::measure::{TextMeasure, indent_text};
use crate::page::{BlockStyle, LineWord, TextLine};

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

#[derive(Debug, Clone)]
struct Word {
    text: Vec<u8>,
    style: Style,
    /// The position of the word in the source ([`ParsedText::add_word`]), kept as its two
    /// fields so that a word takes no more room than without it. The pieces of a word split at
    /// a line end, or because it is wider than the line, keep the position of the word.
    spine: u16,
    byte: u32,
    /// The first piece of a word split at a line end, shown with a hyphen after it; the rest of
    /// the word is the next word, so an interrupted layout joins the two again.
    hyphen_after: bool,
}

impl Word {
    fn new(text: Vec<u8>, style: Style, pos: SourcePos) -> Self {
        Self { text, style, spine: pos.spine, byte: pos.byte, hyphen_after: false }
    }

    fn pos(&self) -> SourcePos {
        SourcePos::new(self.spine, self.byte)
    }

    /// A piece of this word, at its position.
    fn piece(&self, text: Vec<u8>) -> Self {
        Self::new(text, self.style, self.pos())
    }

    /// The text as it is drawn: with its hyphen, if it has one.
    fn into_shown(self) -> Vec<u8> {
        let mut text = self.text;
        if self.hyphen_after {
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
    rtl: bool,
    typesetting: Typesetting,
    /// A line of the block was laid out.
    lines_out: bool,
    /// The words are the last of the block: false in a window of a longer block but the last.
    final_window: bool,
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
            rtl,
            typesetting: Typesetting::CURRENT,
            lines_out: false,
            final_window: true,
        }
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

    pub fn set_rtl(&mut self, rtl: bool) {
        self.rtl = rtl;
    }

    /// Number of words waiting for layout.
    pub fn len(&self) -> usize {
        self.words.len()
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Frees the memory of the word queue while it is empty, as between batches.
    pub fn shrink_to_fit(&mut self) {
        self.words.shrink_to_fit();
    }

    /// Adds a word that starts at `pos` in the source. CJK characters become one word each,
    /// because a line may break between them, each at its own offset from `pos` (saturating).
    /// Returns the position of the last of them, `pos` for a word without them.
    pub fn add_word(&mut self, word: Vec<u8>, style: Style, pos: SourcePos) -> SourcePos {
        if word.is_empty() {
            return pos;
        }
        if !Codepoints::new(&word).any(is_cjk) {
            self.words.push_back(Word::new(word, style, pos));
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
                    self.words.push_back(Word::new(std::mem::take(&mut run), style, at(run_start)));
                }
                let mut single = Vec::with_capacity(4);
                push_codepoint(&mut single, cp);
                self.words.push_back(Word::new(single, style, at(offset)));
            } else {
                if run.is_empty() {
                    run_start = offset;
                }
                push_codepoint(&mut run, cp);
            }
        }
        if !run.is_empty() {
            self.words.push_back(Word::new(run, style, at(run_start)));
        }
        self.words.back().map_or(pos, Word::pos)
    }

    /// Joins the pieces of words that an interrupted layout split at line ends.
    fn rejoin_interrupted_words(&mut self) {
        // Version 2 marked the pieces with a soft hyphen at their end, and so took a word of the
        // content that ends with one for a piece.
        let marked = |word: &Word| !self.typesetting.hyphen_flag && word.text.ends_with(SOFT_HYPHEN);
        let mut index = 0;
        while index < self.words.len() {
            if index + 1 < self.words.len() && (self.words[index].hyphen_after || marked(&self.words[index])) {
                let Some(next) = self.words.remove(index + 1) else { break };
                let word = &mut self.words[index];
                if !word.hyphen_after {
                    word.text.truncate(word.text.len() - SOFT_HYPHEN.len());
                }
                word.hyphen_after = next.hyphen_after;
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
        let space_width = context.measure.space_width();

        self.rejoin_interrupted_words();

        // Windows are cut after the rejoin pass, so no split word straddles a window boundary.
        if self.pending_window_words != 0 || self.words.len() > MAX_WORDS_PER_BLOCK {
            return self.layout_in_windows(context, process_line, include_last_line, should_abort);
        }

        // The first line is narrower by the indent box, so its first word is split against it.
        if self.typesetting.indent_box {
            self.apply_indentation(context.measure);
        }
        if self.hyphenation && !self.pre_split_oversized_words(context, page_width, should_abort) {
            return false;
        }

        let mut widths = self.calculate_word_widths(context);
        let Some(breaks) = self.line_breaks(context, page_width, space_width, &mut widths, should_abort) else {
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
            self.extract_line(index, page_width, space_width, &widths, &breaks, process_line);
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
            window.lines_out = self.lines_out;
            window.words = std::mem::replace(&mut self.words, rest);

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
            let width = own.map_or_else(|| measure.indent_width(self.indent_level), i32::from);
            self.indent = width.max(0);
        } else {
            // Version 2 knew only the setting's spaces.
            first.text.splice(0..0, indent_text(self.indent_level).bytes());
        }
    }

    /// Measures every word without its soft hyphens and stores the stripped text.
    fn calculate_word_widths(&mut self, context: &LayoutContext) -> Vec<u16> {
        self.apply_indentation(context.measure);
        self.words
            .iter_mut()
            .map(|word| {
                word.text = strip_soft_hyphens(&word.text);
                context.measure.text_width(&word.text, word.style) as u16
            })
            .collect()
    }

    /// Greedy line breaking: fills each line and, when the next word does not fit, tries to
    /// split it so that its beginning still fits. Returns the index after the last word of each
    /// line, or `None` if aborted.
    fn line_breaks(
        &mut self,
        context: &LayoutContext,
        page_width: i32,
        space_width: i32,
        widths: &mut Vec<u16>,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> Option<Vec<usize>> {
        let mut breaks = Vec::new();
        // The first word of a line has no space before it; the first line of the block may
        // keep its indent before it.
        let mut indent = self.indent;
        let mut line_width = indent - space_width;
        let mut index = 0;
        while index < widths.len() {
            if index.is_multiple_of(200) && should_abort() {
                return None;
            }
            let word_width = i32::from(widths[index]);
            // A line with a word in it.
            if line_width + word_width + space_width > page_width && line_width - indent > 0 {
                let remaining = page_width - line_width - space_width;
                indent = 0;
                if remaining > 0 && self.try_split_word_for_line_end(context, remaining, index, widths) {
                    // The first piece ends this line; the rest starts the next one.
                    breaks.push(index + 1);
                    line_width = -space_width;
                } else {
                    breaks.push(index);
                    line_width = word_width;
                }
            } else {
                line_width += word_width + space_width;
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
    ) -> bool {
        if !self.hyphenation {
            return false;
        }
        let (word, style) = {
            let word = &self.words[index];
            (word.text.clone(), word.style)
        };
        let breaks = context.hyphenator.break_offsets(&word, false);
        let fitting = rightmost_fit(
            &word,
            breaks.len(),
            |i| context.measure.text_width(&word[..breaks[i].byte_offset], style) <= remaining_width,
            |i| {
                let info = breaks[i];
                let prefix_width = if info.inserts_hyphen {
                    let mut shown = word[..info.byte_offset].to_vec();
                    shown.push(b'-');
                    context.measure.text_width(&shown, style)
                } else {
                    context.measure.text_width(&word[..info.byte_offset], style)
                };
                (prefix_width <= remaining_width).then_some((info, prefix_width))
            },
        );
        let Some((info, prefix_width)) = fitting else { return false };
        let prefix = word[..info.byte_offset].to_vec();
        let suffix = word[info.byte_offset..].to_vec();
        let suffix_width = context.measure.text_width(&suffix, style);
        let suffix = self.words[index].piece(suffix);
        // The hyphen is a flag, not text, so an interrupted layout can join the pieces again.
        self.words[index].text = prefix;
        self.words[index].hyphen_after = info.inserts_hyphen;
        self.words.insert(index + 1, suffix);
        widths[index] = prefix_width as u16;
        widths.insert(index + 1, suffix_width as u16);
        true
    }

    /// Positions the words of one line, removes them from the block and emits the line.
    fn extract_line(
        &mut self,
        break_index: usize,
        page_width: i32,
        space_width: i32,
        widths: &[u16],
        breaks: &[usize],
        process_line: &mut dyn FnMut(TextLine, LineInfo),
    ) {
        let line_break = breaks[break_index];
        let last_break = if break_index > 0 { breaks[break_index - 1] } else { 0 };
        let word_count = line_break - last_break;
        if word_count == 0 {
            return;
        }
        let line_widths = &widths[last_break..line_break];
        // The indent of the first line of the block, once.
        let indent = if break_index == 0 { std::mem::take(&mut self.indent) } else { 0 };

        // Punctuation that attaches to the previous word does not open a gap.
        let width_sum: i32 = line_widths.iter().map(|width| i32::from(*width)).sum();
        let gap_count =
            self.words.iter().take(word_count).skip(1).filter(|word| !is_attaching_punctuation(&word.text)).count()
                as i32;
        let spare_space = page_width - indent - width_sum;
        let is_last_line = break_index == breaks.len() - 1;
        let justified = self.style == BlockStyle::Justified && !is_last_line && gap_count >= 1;
        let spacing = if justified { spare_space / gap_count } else { space_width };
        // The pixels the division left over, one more to each of that many gaps, spread evenly.
        let leftover = if justified && self.typesetting.spread_leftover { (spare_space % gap_count).max(0) } else { 0 };
        let mut gaps_before = 0;
        let mut next_gap = || {
            gaps_before += 1;
            spacing + leftover * gaps_before / gap_count - leftover * (gaps_before - 1) / gap_count
        };

        // Right-to-left text defaults to right alignment.
        let style = if self.rtl && self.style == BlockStyle::Left { BlockStyle::Right } else { self.style };

        let line: Vec<Word> = self.words.drain(..word_count).collect();
        let info = LineInfo {
            words: line[0].pos()..=line[word_count - 1].pos(),
            first: !std::mem::replace(&mut self.lines_out, true),
            last: is_last_line && self.final_window,
        };
        let attaches: Vec<bool> = line.iter().map(|word| is_attaching_punctuation(&word.text)).collect();
        let mut gap_after = |index: usize| {
            if index + 1 >= word_count {
                spacing
            } else if attaches[index + 1] {
                0
            } else {
                next_gap()
            }
        };

        let mut words = Vec::with_capacity(word_count);
        if self.rtl {
            let mut x = page_width - indent;
            if style == BlockStyle::Center {
                x -= (spare_space - gap_count * spacing).max(0) / 2;
            }
            for (index, word) in line.into_iter().enumerate() {
                x = (x - i32::from(line_widths[index])).max(0);
                let style = word.style;
                words.push(LineWord { text: word.into_shown(), x: x as u16, style });
                x -= gap_after(index);
            }
        } else {
            let free_space = (spare_space - gap_count * space_width).max(0);
            let mut x = indent
                + match style {
                    BlockStyle::Right => free_space,
                    BlockStyle::Center => free_space / 2,
                    BlockStyle::Justified | BlockStyle::Left => 0,
                };
            for (index, word) in line.into_iter().enumerate() {
                let style = word.style;
                words.push(LineWord { text: word.into_shown(), x: x.min(page_width) as u16, style });
                x += i32::from(line_widths[index]) + gap_after(index);
            }
        }

        process_line(TextLine { words, style }, info);
    }

    /// Splits words wider than the page into pieces that fit: at their soft hyphens if they have
    /// any, otherwise at hyphenation points, falling back to arbitrary points.
    fn pre_split_oversized_words(
        &mut self,
        context: &LayoutContext,
        page_width: i32,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> bool {
        let fits = |text: &[u8], style: Style, width: i32| context.measure.text_width(text, style) <= width;
        // The first piece of the first word goes on the first line, after the indent box.
        let first_width = page_width - self.indent;
        let width_of = |index: usize, pieces: usize| if index == 0 && pieces == 0 { first_width } else { page_width };
        let mut index = 0;
        let mut visited = 0usize;
        while index < self.words.len() {
            visited += 1;
            if visited.is_multiple_of(50) && should_abort() {
                return false;
            }

            let (word, style) = {
                let word = &self.words[index];
                (word.text.clone(), word.style)
            };
            if fits(&strip_soft_hyphens(&word), style, width_of(index, 0)) {
                index += 1;
                continue;
            }

            let mut fragments: Vec<Vec<u8>> = Vec::new();
            if soft_hyphen_positions(&word).is_empty() {
                // Patterns need the whole word, so the break points are computed once.
                let breaks = context.hyphenator.break_offsets(&word, true);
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
                            fragments.push(remaining.to_vec());
                            break;
                        };
                        fragments.push(piece);
                        start = offset;
                    }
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
            for (offset, text) in fragments.enumerate() {
                let piece = self.words[index].piece(text);
                self.words.insert(index + 1 + offset, piece);
            }
            index += count;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(positions(Typesetting::VERSION_2, 75), [0, 21, 42, 63]);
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
        let mut old = block(BlockStyle::Left, "aaa\u{AD} bbb").with_typesetting(Typesetting::VERSION_2);
        let lines = layout(&mut old, 200, &Hyphenator::new(), true);
        assert_eq!(texts(&lines), ["aaabbb"]);
    }

    #[test]
    fn cjk_characters_are_separate_words_at_their_own_positions() {
        let mut block = ParsedText::new(BlockStyle::Left, 0, true, false);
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
        let mut block = ParsedText::new(BlockStyle::Left, 0, true, false);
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
        let mut block = ParsedText::new(BlockStyle::Left, 2, true, false).with_typesetting(Typesetting::VERSION_2);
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
        assert_eq!(texts(&lay_out(Typesetting::VERSION_2))[0], "\u{2003}abcdefg-");
    }

    /// A right-to-left line keeps its indent on the right, where it starts.
    #[test]
    fn right_to_left_lines_indent_on_the_right() {
        let mut block = ParsedText::new(BlockStyle::Justified, 2, true, true);
        for word in ["aaa", "bbb", "ccc"] {
            block.add_word(word.as_bytes().to_vec(), Style::Regular, SourcePos::START);
        }
        let lines = layout(&mut block, 80, &Hyphenator::new(), true);
        // The first word ends 10 px from the right edge, the gap takes the rest of the line.
        assert_eq!(lines[0].words.iter().map(|word| word.x).collect::<Vec<_>>(), [40, 0]);
    }
}
