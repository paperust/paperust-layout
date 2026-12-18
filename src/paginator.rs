//! The page filler: document events of `paperust-doc` in, pages out.
//!
//! One [`Paginator`] serves every format that emits events: it opens a [`ParsedText`] per block,
//! breaks it into lines, stacks the lines into pages with the paragraph spacing, and stops after a
//! number of pages, to continue later exactly where it stopped. [`Paginated`] pairs it with a
//! source as a [`ContentParser`].
//!
//! The work an event causes is a short queue of steps (add the words of a run, lay out the block,
//! add the spacing, ...). When the page limit stops a step, the step stays at the front of the
//! queue and the next batch begins with it; the next event is pulled only when the queue is
//! empty. The text of a run is copied once, into one buffer of at most `MAX_RUN_BYTES`, and its
//! words go into the block from there (a run of one word moves in as it is). So the paginator
//! never holds borrowed event text, and its state between batches is the page being filled, the
//! open block, the rest of one run and that queue.
//!
//! Formats differ in a few rules of the page filling; each such rule is an option of the
//! paginator, set by the format that needs it, so that every format keeps its pages
//! ([`LongBlocks`]).

use std::cell::Cell;
use std::collections::VecDeque;
use std::io;

use paperust_doc::{Align, Block, Direction, Event, EventSource, InlineStyle, MAX_RUN_BYTES};
use paperust_fonts::Style;
use paperust_hyphen::Hyphenator;

use crate::config::RenderConfig;
use crate::content::{ContentParser, MAX_SECTIONS, Section};
use crate::measure::TextMeasure;
use crate::page::{BlockStyle, Page, PageElement, TextLine};
use crate::parsed_text::{LayoutContext, MAX_WORDS_PER_BLOCK, ParsedText};

/// `should_abort` is polled once per this many events, besides the polls of the line breaking.
const EVENTS_PER_ABORT_CHECK: u32 = 1024;

/// `should_abort` is also polled once per this many soft breaks, the lines of the source, as the
/// Markdown filler before the paginator polled per lines: a line can be long, or a source can
/// drop its words and make no other event.
const SOFT_BREAKS_PER_ABORT_CHECK: u32 = 20;

/// The most steps ever queued: an event makes at most four (`BlockStart` after a block with
/// words: `Drain`, `Spacing`, `Close`, `Open`), and a full block puts `Drain` and `Continue`
/// before the rest of a run.
const MAX_STEPS: usize = 8;

/// One piece of the work of an event.
#[derive(Debug)]
enum Step {
    /// Opens a block with this style: a fresh `ParsedText`.
    Open(Block),
    /// Adds the words of the run to the open block, until the run ends or the block is full.
    Words,
    /// Lays out every word of the open block, its last line too.
    Drain,
    /// Lays out the complete lines of the open block; its last line waits for more words
    /// ([`LongBlocks::KeepLastLine`]).
    Keep,
    /// Goes on with the open block in a fresh `ParsedText`: a paragraph longer than
    /// [`MAX_WORDS_PER_BLOCK`] words is laid out in such pieces.
    Continue,
    /// Adds the space between paragraphs.
    Spacing,
    /// Closes the open block.
    Close,
    /// Ends the page, if anything is on it.
    PageBreak,
    /// Emits the last page and ends the document.
    Finish,
}

/// How a run of steps ended.
enum Outcome {
    /// The queue is empty: the next event is wanted.
    Idle,
    /// The batch has its pages.
    Full,
    /// `should_abort` asked to stop.
    Aborted,
}

/// The page being filled.
#[derive(Default)]
struct Sheet {
    page: Page,
    y: i32,
}

/// What one `paginate` call needs to place lines.
struct Batch<'a> {
    on_page: &'a mut dyn FnMut(Page),
    max_pages: u32,
    created: u32,
    /// Pages emitted since the start of the document.
    total: u32,
    line_height: i32,
    viewport_height: i32,
}

impl Batch<'_> {
    /// Adds a line, starting a new page when the current one is full. Returns false when the
    /// page limit of this batch is reached; the line is then already on the next page.
    fn add_line(&mut self, sheet: &mut Sheet, line: TextLine) -> bool {
        let mut within_limit = true;
        if sheet.y + self.line_height > self.viewport_height {
            within_limit = self.complete_page(sheet);
        }
        sheet.page.elements.push(PageElement::Line { line, x: 0, y: sheet.y as i16 });
        sheet.y += self.line_height;
        within_limit
    }

    /// Emits the page and starts the next; returns false when the page limit is reached.
    fn complete_page(&mut self, sheet: &mut Sheet) -> bool {
        (self.on_page)(std::mem::take(&mut sheet.page));
        self.created += 1;
        self.total += 1;
        sheet.y = 0;
        self.max_pages == 0 || self.created < self.max_pages
    }
}

/// How laying out a block ended.
enum Drained {
    /// Every line is placed.
    Done,
    /// The page limit stopped it; the block keeps the words that are not on a page.
    Full,
    /// `should_abort` stopped it.
    Aborted,
}

/// Lays out the words of `block`, its last line too if `include_last_line`. Lines go to the page
/// until the page limit is reached; the line breaking then stops after the line that started the
/// next page. `first_page` gets the page of the first line placed, if it has none yet.
fn drain(
    block: &mut ParsedText,
    include_last_line: bool,
    context: &LayoutContext,
    sheet: &mut Sheet,
    batch: &mut Batch,
    first_page: &mut Option<u32>,
    should_abort: &mut dyn FnMut() -> bool,
) -> Drained {
    if block.is_empty() {
        return Drained::Done;
    }
    let within_limit = Cell::new(true);
    let completed = block.layout_and_extract_lines(
        context,
        &mut |line| {
            if within_limit.get() {
                if !batch.add_line(sheet, line) {
                    within_limit.set(false);
                }
                first_page.get_or_insert(batch.total);
            }
        },
        include_last_line,
        &mut || !within_limit.get() || should_abort(),
    );
    match (within_limit.get(), completed) {
        (false, _) => Drained::Full,
        (true, true) => Drained::Done,
        (true, false) => Drained::Aborted,
    }
}

fn font_style(style: InlineStyle) -> Style {
    match (style.bold, style.italic) {
        (true, true) => Style::BoldItalic,
        (true, false) => Style::Bold,
        (false, true) => Style::Italic,
        (false, false) => Style::Regular,
    }
}

/// How a block that grows past [`MAX_WORDS_PER_BLOCK`] words is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LongBlocks {
    /// Plain text: once the block holds [`MAX_WORDS_PER_BLOCK`] words it is laid out, its last
    /// line too, and the block goes on in a fresh piece, which indents its first line again.
    #[default]
    Cut,
    /// Markdown: at a [`Event::SoftBreak`], a block of [`MAX_WORDS_PER_BLOCK`] words or more
    /// lays out its complete lines, and its last line waits for the words that follow. The block
    /// is not cut, so nothing shows where this happened, except that the line breaking works in
    /// windows of [`MAX_WORDS_PER_BLOCK`] words, each but the last ending its line. Between soft
    /// breaks the block takes every word, so the source bounds it by breaking long lines.
    KeepLastLine,
}

/// Lays out the events of a document into pages, a batch at a time.
///
/// What it does with each event:
/// - `Language`: with hyphenation on in the [`RenderConfig`], the patterns of that language
///   hyphenate the words laid out from then on.
/// - `Direction`: right-to-left (or back) for the open block and the blocks after it.
/// - `BlockStart`: opens a block; a block still open is closed first. Alignment
///   [`Align::Default`] is the reader's paragraph setting; the first line is indented by the
///   setting.
/// - `Run`: its words join the open block (a paragraph opens for words outside any block). A
///   block that grows past [`MAX_WORDS_PER_BLOCK`] words is laid out as [`LongBlocks`] says.
///   `glue` is not followed yet: the run starts a new word.
/// - `LineBreak`: lays out the words of the open block and goes on in a fresh piece, as a block
///   that reaches [`MAX_WORDS_PER_BLOCK`] words does with [`LongBlocks::Cut`]: no spacing, the
///   first line indented.
/// - `SoftBreak`: nothing, except with [`LongBlocks::KeepLastLine`].
/// - `BlockEnd`: lays out the block and adds the paragraph spacing after a block with words.
/// - `Chapter`: the open block starts a chapter, listed by [`Paginator::sections`] with the page
///   of the block's first line, up to [`MAX_SECTIONS`].
/// - `PageBreak`: lays out the words so far and ends the page.
/// - `Image` and `Anchor`: ignored so far; no format that emits them is paginated here yet.
///
/// These are the rules of the parsers this paginator replaced (plain text, Markdown), kept so
/// that their pages stay the same; see `docs/DOC_IR.md` of the paperust repository.
pub struct Paginator {
    config: RenderConfig,
    hyphenator: Hyphenator,
    rtl: bool,
    sheet: Sheet,
    /// The style of the open block.
    open: Option<Block>,
    /// The words of the open block not on a page yet.
    block: Option<ParsedText>,
    /// The text of the last run, its words from `cursor` on not in the block yet, and its style.
    run: Vec<u8>,
    cursor: usize,
    run_style: Style,
    steps: VecDeque<Step>,
    finished: bool,
    error: Option<io::Error>,
    long_blocks: LongBlocks,
    /// Pages emitted since the start of the document.
    pages: u32,
    /// The page of the first line of the open block, once it has one.
    block_page: Option<u32>,
    /// The title of the chapter the open block starts, until its first line is placed.
    chapter: Option<String>,
    sections: Vec<Section>,
}

impl Paginator {
    pub fn new(config: RenderConfig) -> Self {
        Self {
            config,
            hyphenator: Hyphenator::new(),
            rtl: false,
            sheet: Sheet::default(),
            open: None,
            block: None,
            run: Vec::new(),
            cursor: 0,
            run_style: Style::Regular,
            steps: VecDeque::with_capacity(MAX_STEPS),
            finished: false,
            error: None,
            long_blocks: LongBlocks::Cut,
            pages: 0,
            block_page: None,
            chapter: None,
            sections: Vec::new(),
        }
    }

    /// Lays out blocks longer than [`MAX_WORDS_PER_BLOCK`] words by `rule`.
    pub fn with_long_blocks(mut self, rule: LongBlocks) -> Self {
        self.long_blocks = rule;
        self
    }

    /// The chapters so far, with the pages of their first lines counted from the start of the
    /// document.
    pub fn sections(&self) -> &[Section] {
        &self.sections
    }

    /// True once the last page is emitted.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// The error of the source that stopped the last [`Paginator::paginate`] call, if one did.
    pub fn last_error(&self) -> Option<&io::Error> {
        self.error.as_ref()
    }

    /// Pulls events from `source` and lays them out until `max_pages` pages (0 means no limit)
    /// are handed to `on_page` or the document ends. The page that holds the line after the
    /// limit is kept for the next call.
    ///
    /// Returns false if the source fails or `should_abort` stops the work; the paginator and
    /// the source then stay where they were, and a later call goes on. The source is paused
    /// before the call returns.
    pub fn paginate(
        &mut self,
        source: &mut dyn EventSource,
        measure: &dyn TextMeasure,
        on_page: &mut dyn FnMut(Page),
        max_pages: u32,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> bool {
        self.error = None;
        let ok = self.pull(source, measure, on_page, max_pages, should_abort);
        source.pause();
        // A block whose lines are all placed waits only for its spacing and its end.
        if let Some(block) = self.block.as_mut().filter(|block| block.is_empty()) {
            block.shrink_to_fit();
        }
        ok
    }

    fn pull(
        &mut self,
        source: &mut dyn EventSource,
        measure: &dyn TextMeasure,
        on_page: &mut dyn FnMut(Page),
        max_pages: u32,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> bool {
        let mut batch = Batch {
            on_page,
            max_pages,
            created: 0,
            total: self.pages,
            line_height: self.config.line_height(measure.line_height()),
            viewport_height: i32::from(self.config.viewport_height),
        };
        let (mut events, mut soft_breaks) = (0u32, 0u32);
        let ok = loop {
            match self.run_steps(&mut batch, measure, should_abort) {
                Outcome::Idle => {}
                Outcome::Full => break true,
                Outcome::Aborted => break false,
            }
            if self.finished {
                break true;
            }
            events += 1;
            let lines_due = soft_breaks == SOFT_BREAKS_PER_ABORT_CHECK;
            if lines_due {
                soft_breaks = 0;
            }
            if (lines_due || events.is_multiple_of(EVENTS_PER_ABORT_CHECK)) && should_abort() {
                break false;
            }
            match source.next_event() {
                Err(error) => {
                    self.error = Some(error);
                    break false;
                }
                Ok(None) => self.steps.extend([Step::Drain, Step::Finish]),
                Ok(Some(located)) => {
                    soft_breaks += u32::from(matches!(located.event, Event::SoftBreak));
                    self.take(located.event);
                }
            }
        };
        self.pages = batch.total;
        ok
    }

    /// Turns an event into steps, or applies it at once when it places nothing.
    fn take(&mut self, event: Event) {
        match event {
            Event::Language(tag) => {
                if self.config.hyphenation {
                    self.hyphenator = Hyphenator::for_language(tag);
                }
            }
            Event::Direction(direction) => {
                self.rtl = direction == Direction::Rtl;
                if let Some(block) = self.block.as_mut() {
                    block.set_rtl(self.rtl);
                }
            }
            Event::BlockStart(block) => {
                self.end_block();
                self.steps.push_back(Step::Open(block));
            }
            // `glue` is not followed yet: words of mixed style are two words, as HTML lays
            // them out today.
            Event::Run { text, style, glue: _ } => {
                debug_assert!(text.len() <= MAX_RUN_BYTES, "a run of {} bytes", text.len());
                if self.open.is_none() {
                    self.steps.push_back(Step::Open(Block::PARAGRAPH));
                }
                self.run.clear();
                self.run.extend_from_slice(text);
                self.cursor = 0;
                self.run_style = font_style(style);
                self.steps.push_back(Step::Words);
            }
            Event::LineBreak => {
                if self.open.is_some() {
                    self.steps.extend([Step::Drain, Step::Continue]);
                }
            }
            Event::SoftBreak => {
                if self.long_blocks == LongBlocks::KeepLastLine
                    && self.block.as_ref().is_some_and(|block| block.len() >= MAX_WORDS_PER_BLOCK)
                {
                    self.steps.push_back(Step::Keep);
                }
            }
            Event::Chapter(title) => {
                if self.open.is_some() {
                    match self.block_page {
                        Some(page) => self.add_section(page, title.to_string()),
                        None => self.chapter = Some(title.to_string()),
                    }
                }
            }
            Event::PageBreak => self.steps.extend([Step::Drain, Step::PageBreak]),
            Event::BlockEnd => self.end_block(),
            Event::Image(_) | Event::Anchor(_) => {}
        }
    }

    /// The steps that close the open block: its lines and the paragraph spacing, if it has
    /// words.
    fn end_block(&mut self) {
        if self.open.is_none() {
            return;
        }
        if self.block.as_ref().is_some_and(|block| !block.is_empty()) {
            self.steps.extend([Step::Drain, Step::Spacing]);
        }
        self.steps.push_back(Step::Close);
    }

    fn add_section(&mut self, page: u32, title: String) {
        if self.sections.len() < MAX_SECTIONS {
            self.sections.push(Section { page, title });
        }
    }

    fn new_block(&self, block: Block) -> ParsedText {
        let style = match block.align {
            Align::Default => self.config.paragraph_alignment,
            Align::Left => BlockStyle::Left,
            Align::Center => BlockStyle::Center,
            Align::Right => BlockStyle::Right,
            Align::Justify => BlockStyle::Justified,
        };
        ParsedText::new(style, self.config.indent_level, self.config.hyphenation, self.rtl)
    }

    /// Runs the queued steps until the queue is empty or the batch has to stop.
    fn run_steps(
        &mut self,
        batch: &mut Batch,
        measure: &dyn TextMeasure,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> Outcome {
        while let Some(step) = self.steps.pop_front() {
            debug_assert!(self.steps.len() < MAX_STEPS, "{} steps queued", self.steps.len() + 1);
            match step {
                Step::Open(block) => {
                    self.block = Some(self.new_block(block));
                    self.open = Some(block);
                    (self.block_page, self.chapter) = (None, None);
                }
                Step::Words => {
                    let open = *self.open.get_or_insert(Block::PARAGRAPH);
                    if self.block.is_none() {
                        self.block = Some(self.new_block(open));
                    }
                    let Some(block) = self.block.as_mut() else { continue };
                    while let Some((start, end)) = next_word(&self.run, self.cursor) {
                        // A run of one word, as plain text gives, moves into the block whole.
                        let word = if (start, end) == (0, self.run.len()) {
                            std::mem::take(&mut self.run)
                        } else {
                            self.run[start..end].to_vec()
                        };
                        block.add_word(word, self.run_style);
                        self.cursor = end;
                        if self.long_blocks == LongBlocks::Cut && block.len() >= MAX_WORDS_PER_BLOCK {
                            if next_word(&self.run, end).is_some() {
                                self.steps.push_front(Step::Words);
                            }
                            self.steps.push_front(Step::Continue);
                            self.steps.push_front(Step::Drain);
                            break;
                        }
                    }
                }
                Step::Drain | Step::Keep => {
                    let Some(block) = self.block.as_mut() else { continue };
                    let hyphenator = self.hyphenator;
                    let context =
                        LayoutContext { measure, hyphenator: &hyphenator, viewport_width: self.config.viewport_width };
                    let whole = matches!(step, Step::Drain);
                    let drained =
                        drain(block, whole, &context, &mut self.sheet, batch, &mut self.block_page, should_abort);
                    let left = !block.is_empty();
                    if let Some(page) = self.block_page
                        && let Some(title) = self.chapter.take()
                    {
                        self.add_section(page, title);
                    }
                    match drained {
                        Drained::Done => {}
                        Drained::Full => {
                            if left {
                                self.steps.push_front(step);
                            }
                            return Outcome::Full;
                        }
                        Drained::Aborted => {
                            self.steps.push_front(step);
                            return Outcome::Aborted;
                        }
                    }
                }
                Step::Continue => {
                    if let Some(open) = self.open {
                        self.block = Some(self.new_block(open));
                    }
                }
                Step::Spacing => self.sheet.y += self.config.paragraph_spacing(batch.line_height),
                Step::Close => {
                    self.open = None;
                    self.block = None;
                    (self.block_page, self.chapter) = (None, None);
                }
                Step::PageBreak => {
                    if !self.sheet.page.elements.is_empty() && !batch.complete_page(&mut self.sheet) {
                        return Outcome::Full;
                    }
                }
                Step::Finish => {
                    if !self.sheet.page.elements.is_empty() {
                        (batch.on_page)(std::mem::take(&mut self.sheet.page));
                        batch.total += 1;
                    }
                    self.finished = true;
                    self.steps.clear();
                }
            }
        }
        Outcome::Idle
    }
}

/// The bounds of the next word of `run` at or after `from`: words are separated by spaces.
fn next_word(run: &[u8], from: usize) -> Option<(usize, usize)> {
    let start = from + run.get(from..)?.iter().position(|byte| *byte != b' ')?;
    let end = run[start..].iter().position(|byte| *byte == b' ').map_or(run.len(), |len| start + len);
    Some((start, end))
}

/// A [`ContentParser`] made of an event source and the [`Paginator`].
pub struct Paginated<S> {
    source: S,
    paginator: Paginator,
}

impl<S: EventSource> Paginated<S> {
    pub fn new(source: S, config: RenderConfig) -> Self {
        Self { source, paginator: Paginator::new(config) }
    }

    /// Lays out blocks longer than [`MAX_WORDS_PER_BLOCK`] words by `rule`.
    pub fn with_long_blocks(mut self, rule: LongBlocks) -> Self {
        self.paginator = self.paginator.with_long_blocks(rule);
        self
    }

    /// The error of the source that stopped the last batch, if one did.
    pub fn last_error(&self) -> Option<&io::Error> {
        self.paginator.last_error()
    }
}

impl<S: EventSource> ContentParser for Paginated<S> {
    fn parse_pages(
        &mut self,
        measure: &dyn TextMeasure,
        on_page: &mut dyn FnMut(Page),
        max_pages: u32,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> bool {
        self.paginator.paginate(&mut self.source, measure, on_page, max_pages, should_abort)
    }

    fn has_more_content(&self) -> bool {
        !self.paginator.is_finished()
    }

    fn progress(&self) -> (u64, u64) {
        let progress = self.source.progress();
        (progress.done, progress.total)
    }

    fn sections(&self) -> &[Section] {
        self.paginator.sections()
    }
}
