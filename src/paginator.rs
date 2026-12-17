//! The page filler: document events of `paperust-doc` in, pages out.
//!
//! One [`Paginator`] serves every format that emits events: it opens a [`ParsedText`] per block,
//! breaks it into lines, stacks the lines into pages with the paragraph spacing, and stops after a
//! number of pages, to continue later exactly where it stopped. [`Paginated`] pairs it with a
//! source as a [`ContentParser`].
//!
//! The work an event causes is a short queue of steps (add a word, lay out the block, add the
//! spacing, ...). When the page limit stops a step, the step stays at the front of the queue and
//! the next batch begins with it; the next event is pulled only when the queue is empty. So the
//! paginator never holds borrowed event text, and its state between batches is the page being
//! filled, the open block and that queue.

use std::cell::Cell;
use std::collections::VecDeque;

use paperust_doc::{Align, Block, Direction, Event, EventSource, InlineStyle};
use paperust_fonts::Style;
use paperust_hyphen::Hyphenator;

use crate::config::RenderConfig;
use crate::content::ContentParser;
use crate::measure::TextMeasure;
use crate::page::{BlockStyle, Page, PageElement, TextLine};
use crate::parsed_text::{LayoutContext, MAX_WORDS_PER_BLOCK, ParsedText};

/// `should_abort` is polled once per this many events, besides the polls of the line breaking.
const EVENTS_PER_ABORT_CHECK: u32 = 1024;

/// One piece of the work of an event.
#[derive(Debug)]
enum Step {
    /// Opens a block with this style: a fresh `ParsedText`.
    Open(Block),
    /// Adds a word to the open block.
    Word(Vec<u8>, Style),
    /// Lays out every word of the open block, its last line too.
    Drain,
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

/// Lays out every word of `block`. Lines go to the page until the page limit is reached; the
/// line breaking then stops after the line that started the next page.
fn drain(
    block: &mut ParsedText,
    context: &LayoutContext,
    sheet: &mut Sheet,
    batch: &mut Batch,
    should_abort: &mut dyn FnMut() -> bool,
) -> Drained {
    if block.is_empty() {
        return Drained::Done;
    }
    let within_limit = Cell::new(true);
    let completed = block.layout_and_extract_lines(
        context,
        &mut |line| {
            if within_limit.get() && !batch.add_line(sheet, line) {
                within_limit.set(false);
            }
        },
        true,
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
///   block that reaches [`MAX_WORDS_PER_BLOCK`] words is laid out at once and the paragraph goes
///   on in a fresh piece, which indents its first line again.
/// - `BlockEnd`: lays out the block and adds the paragraph spacing after a block with words.
/// - `PageBreak`: lays out the words so far and ends the page.
/// - `Image` and `Anchor`: ignored so far; no format that emits them is paginated here yet.
///
/// These are the rules of the plain text parser this paginator replaced, kept so that its
/// pages stay the same; see `docs/DOC_IR.md` of the paperust repository.
pub struct Paginator {
    config: RenderConfig,
    hyphenator: Hyphenator,
    rtl: bool,
    sheet: Sheet,
    /// The style of the open block.
    open: Option<Block>,
    /// The words of the open block not on a page yet.
    block: Option<ParsedText>,
    steps: VecDeque<Step>,
    finished: bool,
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
            steps: VecDeque::new(),
            finished: false,
        }
    }

    /// True once the last page is emitted.
    pub fn is_finished(&self) -> bool {
        self.finished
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
        let ok = self.pull(source, measure, on_page, max_pages, should_abort);
        source.pause();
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
            line_height: self.config.line_height(measure.line_height()),
            viewport_height: i32::from(self.config.viewport_height),
        };
        let mut events = 0u32;
        loop {
            match self.run_steps(&mut batch, measure, should_abort) {
                Outcome::Idle => {}
                Outcome::Full => return true,
                Outcome::Aborted => return false,
            }
            if self.finished {
                return true;
            }
            events += 1;
            if events.is_multiple_of(EVENTS_PER_ABORT_CHECK) && should_abort() {
                return false;
            }
            match source.next_event() {
                Err(_) => return false,
                Ok(None) => self.steps.extend([Step::Drain, Step::Finish]),
                Ok(Some(located)) => self.take(located.event),
            }
        }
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
            Event::Run { text, style } => {
                if self.open.is_none() {
                    self.steps.push_back(Step::Open(Block::PARAGRAPH));
                }
                let style = font_style(style);
                let words = text.split(|byte| *byte == b' ').filter(|word| !word.is_empty());
                self.steps.extend(words.map(|word| Step::Word(word.to_vec(), style)));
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
            match step {
                Step::Open(block) => {
                    self.block = Some(self.new_block(block));
                    self.open = Some(block);
                }
                Step::Word(word, style) => {
                    let open = *self.open.get_or_insert(Block::PARAGRAPH);
                    if self.block.is_none() {
                        self.block = Some(self.new_block(open));
                    }
                    if let Some(block) = self.block.as_mut() {
                        block.add_word(word, style);
                        if block.len() >= MAX_WORDS_PER_BLOCK {
                            self.steps.push_front(Step::Continue);
                            self.steps.push_front(Step::Drain);
                        }
                    }
                }
                Step::Drain => {
                    let Some(block) = self.block.as_mut() else { continue };
                    let hyphenator = self.hyphenator;
                    let context =
                        LayoutContext { measure, hyphenator: &hyphenator, viewport_width: self.config.viewport_width };
                    match drain(block, &context, &mut self.sheet, batch, should_abort) {
                        Drained::Done => {}
                        Drained::Full => {
                            if !block.is_empty() {
                                self.steps.push_front(Step::Drain);
                            }
                            return Outcome::Full;
                        }
                        Drained::Aborted => {
                            self.steps.push_front(Step::Drain);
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
                }
                Step::PageBreak => {
                    if !self.sheet.page.elements.is_empty() && !batch.complete_page(&mut self.sheet) {
                        return Outcome::Full;
                    }
                }
                Step::Finish => {
                    if !self.sheet.page.elements.is_empty() {
                        (batch.on_page)(std::mem::take(&mut self.sheet.page));
                    }
                    self.finished = true;
                    self.steps.clear();
                }
            }
        }
        Outcome::Idle
    }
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
}
