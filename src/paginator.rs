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
//! ([`LongBlocks`], [`Paginator::with_html_blocks`]). Pictures come as [`Event::Image`] with the
//! handle an image sink gave them; [`Paginated::with_image_names`] names the file a page shows for
//! a handle. [`Event::Anchor`]s are bound to the pages of what follows them
//! ([`Paginator::anchor_page`]).

use std::cell::Cell;
use std::io;
use std::ops::RangeInclusive;

use paperust_doc::{
    Align, Block, Direction, Event, EventSource, Image, ImageHandle, InlineStyle, Insets, MAX_RUN_BYTES, SourcePos,
};
use paperust_fonts::Style;
use paperust_hyphen::Hyphenator;

use crate::config::LayoutSettings;
use crate::content::{ContentParser, MAX_SECTIONS, Section, push_title_word};
use crate::measure::TextMeasure;
use crate::page::{BlockStyle, Page, PageElement, Placed, TextLine};
use crate::parsed_text::{LayoutContext, MAX_WORDS_PER_BLOCK, ParsedText};

/// `should_abort` is polled once per this many events, besides the polls of the line breaking.
const EVENTS_PER_ABORT_CHECK: u32 = 1024;

/// `should_abort` is also polled once per this many soft breaks, the lines of the source, as the
/// Markdown filler before the paginator polled per lines: a line can be long, or a source can
/// drop its words and make no other event.
const SOFT_BREAKS_PER_ABORT_CHECK: u32 = 20;

/// The most steps ever queued: an event makes at most four (`BlockStart` after a block with
/// words: `Drain`, `Spacing`, `Close`, `Open`), and a full block puts `Drain` (or `Keep`) and
/// `Continue` before the rest of a run.
const MAX_STEPS: usize = 8;

/// The first [`Paginator::mark`]: a window's worth of words.
const MARK: u32 = MAX_WORDS_PER_BLOCK as u32;

/// Most anchors waiting at once for the page of what follows them, as in the HTML filler before
/// the paginator; when one more comes, every waiting anchor takes the page on which it came.
const MAX_PENDING_ANCHORS: usize = 32;

/// One piece of the work of an event.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// Opens the block of the last [`Event::BlockStart`] (`Paginator::opening`): a fresh
    /// `ParsedText`.
    Open,
    /// Gives the open block, which has no words waiting, the style and insets of the last
    /// [`Event::BlockStart`] ([`Paginator::with_html_blocks`]): its `ParsedText` goes on.
    Restyle,
    /// Adds the words of the run to the open block, until the run ends or the block is full.
    Words,
    /// Adds the run to the open block as one word ([`Event::Marker`]).
    Marker,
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
    /// Adds an empty line ([`Event::EmptyLine`]).
    Gap,
    /// Places the picture of the last [`Event::Image`].
    Picture,
    /// Closes the open block.
    Close,
    /// Ends the page, if anything is on it (with [`Paginator::with_html_blocks`] in any case),
    /// and starts the next line at its top; a chapter that waits for the break
    /// ([`Event::ChapterStart`]) starts on the new page.
    PageBreak,
    /// Emits the last page and ends the document.
    Finish,
}

/// The steps queued, in a ring that needs no heap.
struct Steps {
    items: [Step; MAX_STEPS],
    head: u8,
    len: u8,
}

impl Steps {
    const EMPTY: Self = Self { items: [Step::Finish; MAX_STEPS], head: 0, len: 0 };

    fn index(&self, offset: u8) -> usize {
        usize::from((self.head + offset) % MAX_STEPS as u8)
    }

    fn push_back(&mut self, step: Step) {
        // A step more than the queue holds would overwrite the first; debug builds catch it.
        debug_assert!(usize::from(self.len) < MAX_STEPS, "more than {MAX_STEPS} steps queued");
        let index = self.index(self.len);
        self.items[index] = step;
        self.len = (self.len + 1).min(MAX_STEPS as u8);
    }

    fn push_front(&mut self, step: Step) {
        debug_assert!(usize::from(self.len) < MAX_STEPS, "more than {MAX_STEPS} steps queued");
        self.head = self.index(MAX_STEPS as u8 - 1) as u8;
        self.items[usize::from(self.head)] = step;
        self.len = (self.len + 1).min(MAX_STEPS as u8);
    }

    fn extend<const N: usize>(&mut self, steps: [Step; N]) {
        for step in steps {
            self.push_back(step);
        }
    }

    fn pop_front(&mut self) -> Option<Step> {
        if self.len == 0 {
            return None;
        }
        let step = self.items[usize::from(self.head)];
        self.head = self.index(1) as u8;
        self.len -= 1;
        Some(step)
    }

    /// True if a queued step still needs the run.
    fn need_run(&self) -> bool {
        (0..self.len).any(|offset| matches!(self.items[self.index(offset)], Step::Words | Step::Marker))
    }

    fn clear(&mut self) {
        self.len = 0;
    }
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
    /// The start of the last page emitted: no page starts before it ([`Page::start`]).
    floor: SourcePos,
    /// The position of the last event taken, where a page without words or pictures starts.
    last: SourcePos,
    /// The position of the first word or picture placed since [`Paginator::wait_for_content`],
    /// for the chapters and parts that wait for it.
    placed: Option<SourcePos>,
}

impl Sheet {
    /// Puts a line or a picture at `pos` on the page. Returns its position as the page counts
    /// it: never before the start of the page.
    fn push(&mut self, element: PageElement, pos: SourcePos) -> SourcePos {
        let pos = pos.max(self.floor);
        if self.page.elements.is_empty() {
            self.page.start = pos;
        }
        self.page.elements.push(element);
        self.placed.get_or_insert(pos);
        pos
    }

    /// Takes the page to emit, with its start. An empty page counts as placed content.
    fn take_page(&mut self) -> Page {
        if self.page.elements.is_empty() {
            self.page.start = self.last.max(self.floor);
            self.placed.get_or_insert(self.page.start);
        }
        self.floor = self.page.start;
        std::mem::take(&mut self.page)
    }
}

/// Names the file of a picture by the handle its image sink gave it.
type ImageNames = dyn Fn(ImageHandle) -> String;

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
    /// Adds a line whose first word is at `pos`, starting a new page when the current one is
    /// full. Returns false when the page limit of this batch is reached (the line is then
    /// already on the next page), and the position of the line as the page counts it.
    fn add_line(&mut self, sheet: &mut Sheet, line: TextLine, pos: SourcePos, x: i16) -> (bool, SourcePos) {
        let mut within_limit = true;
        if sheet.y + self.line_height > self.viewport_height {
            within_limit = self.complete_page(sheet);
        }
        let y = sheet.y as i16;
        let pos = sheet.push(PageElement::Line { line, x, y }, pos);
        sheet.y += self.line_height;
        (within_limit, pos)
    }

    /// Emits the page and starts the next; returns false when the page limit is reached.
    fn complete_page(&mut self, sheet: &mut Sheet) -> bool {
        (self.on_page)(sheet.take_page());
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

/// Where the lines of a block go: the page being filled, the batch, the horizontal position of
/// the lines, and where the block's first line went and the anchors to bind, which the lines set.
struct Placing<'a, 'b> {
    sheet: &'a mut Sheet,
    batch: &'a mut Batch<'b>,
    x: i16,
    first_line: &'a mut Option<Placed>,
    anchors: Option<&'a mut Anchors>,
}

/// A line with the positions of its first and last words.
type SpannedLine = (TextLine, RangeInclusive<SourcePos>);

/// Lines of a block that its line breaking gave past the page limit, waiting for the next batch
/// ([`Paginator::with_html_blocks`]). The line breaking of a block runs to its end, as it would
/// without a limit, so that the lines do not depend on where a batch ended. Without it the line
/// breaking stops at the limit and starts again on the words left in the next batch, as the
/// fillers of plain text, Markdown and FB2 did.
#[derive(Default)]
struct Overflow {
    enabled: bool,
    /// Last to first: the next line to place is the last.
    lines: Vec<SpannedLine>,
    /// The line breaking that gave them ran to its end: what the block holds is its last line,
    /// left for the words that follow.
    complete: bool,
}

/// Lays out the words of `block`, its last line too if `include_last_line`, after the lines that
/// waited in `overflow`. Lines go to the page until the page limit is reached, and then into
/// `overflow` if it is enabled; otherwise the line breaking stops after the line that started the
/// next page. `first_line` gets the page and position of the first line placed, if it has none.
fn drain(
    block: &mut ParsedText,
    overflow: &mut Overflow,
    include_last_line: bool,
    context: &LayoutContext,
    placing: Placing,
    should_abort: &mut dyn FnMut() -> bool,
) -> Drained {
    let Placing { sheet, batch, x, first_line, mut anchors } = placing;
    let within_limit = Cell::new(true);
    let mut place = |line: TextLine, span: RangeInclusive<SourcePos>, overflow: &mut Vec<SpannedLine>| {
        if !within_limit.get() {
            overflow.push((line, span));
            return;
        }
        let (fits, pos) = batch.add_line(sheet, line, *span.start(), x);
        if !fits {
            within_limit.set(false);
        }
        first_line.get_or_insert(Placed { page: batch.total, pos });
        if let Some(anchors) = anchors.as_deref_mut() {
            anchors.bind_line(&span, batch.total);
        }
    };
    if !overflow.lines.is_empty() {
        while within_limit.get()
            && let Some((line, span)) = overflow.lines.pop()
        {
            place(line, span, &mut Vec::new());
        }
        if !within_limit.get() && !overflow.lines.is_empty() {
            return Drained::Full;
        }
        // The lines of a long block are many; their queue is not kept for the next.
        overflow.lines = Vec::new();
        if overflow.complete {
            return if within_limit.get() { Drained::Done } else { Drained::Full };
        }
    }
    if block.is_empty() {
        return if within_limit.get() { Drained::Done } else { Drained::Full };
    }
    let lines = &mut overflow.lines;
    let past_limit = overflow.enabled;
    let completed = block.layout_and_extract_lines(
        context,
        &mut |line, span| place(line, span, lines),
        include_last_line,
        &mut || !(past_limit || within_limit.get()) || should_abort(),
    );
    overflow.complete = completed;
    overflow.lines.reverse();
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
    /// FB2 (and HTML): checked as the words of runs arrive, a block that reaches a mark lays out
    /// its complete lines, and its last line waits, as with [`LongBlocks::KeepLastLine`]. The
    /// mark is [`MAX_WORDS_PER_BLOCK`] words in a fresh block; after each such layout it moves on
    /// to [`MAX_WORDS_PER_BLOCK`] words, or that many past the words still waiting when the last
    /// line alone is that long, so that the block never grows past the window of the line
    /// breaking (which would break the line there). [`Event::Marker`] words are not checked.
    MovingMark,
    /// HTML: as [`LongBlocks::MovingMark`], but the mark is checked at an [`Event::SoftBreak`]
    /// only, where the source says so (the HTML filler before the paginator checked it after a
    /// word that white space ends and at the end of a text of the markup), not at every word.
    MarkAtSoftBreak,
}

/// An anchor that waits for the page of what follows it ([`Event::Anchor`]).
struct PendingAnchor {
    spine: u16,
    /// The [`id_hash`] of its id.
    id: u64,
    /// The position of the first word after the anchor, once that word is in the block.
    word: Option<SourcePos>,
    /// The page on which the anchor came and its own position, for an anchor that waits too
    /// long.
    fallback: Placed,
}

/// An anchor id as it is kept: its 64-bit FNV-1a hash. Ids are compared within one file of the
/// book, where a collision of two that something refers to is not to be expected.
fn id_hash(id: &str) -> u64 {
    id.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3))
}

/// An anchor bound to where its content is: the spine of its position, the [`id_hash`] of its
/// id, and its page and the position of what follows it.
struct BoundAnchor {
    spine: u16,
    id: u64,
    at: Placed,
}

/// Anchors and parts ([`Paginator::anchor`], [`Paginator::part_start`]).
#[derive(Default)]
struct Anchors {
    bound: Vec<BoundAnchor>,
    pending: Vec<PendingAnchor>,
    /// The first page of each part reached so far, by spine, with the position of its first word
    /// or picture ([`Paginator::with_html_blocks`]); [`SourcePos::START`] until it has one.
    part_starts: Vec<Placed>,
    /// The parts before this spine are laid out to their end.
    parts_done: u16,
}

impl Anchors {
    fn find(&self, spine: u16, id: &str) -> Option<Placed> {
        self.find_hash(spine, id_hash(id))
    }

    fn find_hash(&self, spine: u16, id: u64) -> Option<Placed> {
        self.bound.iter().find(|bound| bound.spine == spine && bound.id == id).map(|bound| bound.at)
    }

    /// An anchor at `pos` comes while `page` is being filled.
    fn defer(&mut self, pos: SourcePos, id: &str, page: u32) {
        if id.is_empty() {
            return;
        }
        let (spine, id) = (pos.spine, id_hash(id));
        if self.find_hash(spine, id).is_some()
            || self.pending.iter().any(|pending| pending.spine == spine && pending.id == id)
        {
            return;
        }
        if self.pending.len() >= MAX_PENDING_ANCHORS {
            for pending in std::mem::take(&mut self.pending) {
                self.bound.push(BoundAnchor { spine: pending.spine, id: pending.id, at: pending.fallback });
            }
        }
        self.pending.push(PendingAnchor { spine, id, word: None, fallback: Placed { page, pos } });
    }

    /// The word at `pos` is about to join the block: it is what follows every anchor still
    /// waiting for a word.
    fn note_word(&mut self, pos: SourcePos) {
        for pending in &mut self.pending {
            pending.word.get_or_insert(pos);
        }
    }

    /// Binds the anchors waiting for which `takes` gives a position to `page` and that position.
    fn bind_where(&mut self, page: u32, takes: impl Fn(&PendingAnchor) -> Option<SourcePos>) {
        let bound = &mut self.bound;
        self.pending.retain(|pending| {
            let taken = takes(pending);
            if let Some(pos) = taken {
                bound.push(BoundAnchor { spine: pending.spine, id: pending.id, at: Placed { page, pos } });
            }
            taken.is_none()
        });
    }

    /// Binds the anchors whose first word is in a line of words at these positions on `page`.
    fn bind_line(&mut self, words: &RangeInclusive<SourcePos>, page: u32) {
        if !self.pending.is_empty() {
            self.bind_where(page, |pending| pending.word.filter(|word| words.contains(word)));
        }
    }

    /// A picture at `pos` is placed on `page`: the anchors waiting without a word take it.
    fn bind_picture(&mut self, page: u32, pos: SourcePos) {
        self.bind_where(page, |pending| pending.word.is_none().then_some(pos));
    }

    /// A part ends on `page`, at `pos`: every anchor still waiting takes it.
    fn bind_all(&mut self, page: u32, pos: SourcePos) {
        self.bind_where(page, |_| Some(pos));
        self.pending = Vec::new();
        // Kept for the rest of the book: no room to spare.
        self.bound.shrink_to_fit();
    }

    /// An event of the part `spine` comes while `page` is being filled: the parts before it are
    /// done, and it and every part skipped start there. Returns the index of the first part
    /// added, whose position waits for the next word or picture.
    fn reach_part(&mut self, spine: u16, page: u32) -> Option<usize> {
        let first = self.part_starts.len();
        while self.part_starts.len() <= usize::from(spine) {
            self.part_starts.push(Placed { page, pos: SourcePos::START });
        }
        self.parts_done = self.parts_done.max(spine);
        (self.part_starts.len() > first).then_some(first)
    }
}

/// Lays out the events of a document into pages, a batch at a time.
///
/// What it does with each event:
/// - `Language`: with hyphenation on in the [`LayoutSettings`], the patterns of that language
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
/// - `Marker`: one word in the open block (a paragraph opens outside any block), its spaces kept.
/// - `EmptyLine`: lays out the words of the open block so far, which goes on in a fresh piece,
///   and moves the next line down by one line height.
/// - `BlockEnd`: lays out the block and adds the paragraph spacing after a block with words.
/// - `Chapter`: the open block starts a chapter, listed by [`Paginator::sections`] with the page
///   of the block's first line, up to [`MAX_SECTIONS`].
/// - `ChapterStart`: a chapter starts on the page being filled, or on the page opened by a
///   `PageBreak` that comes next, unless the last chapter starts on that page.
/// - `TitleStart` and `TitleEnd`: the words of the runs between them name the last chapter if
///   it has no title when the title starts, up to [`MAX_SECTION_TITLE_BYTES`](crate::MAX_SECTION_TITLE_BYTES).
/// - `PageBreak`: lays out the words so far and ends the page, if anything is on it; the next
///   line goes to the top of a page either way.
/// - `Image`: lays out the words of the open block so far, which goes on in a fresh piece, and
///   places the picture as the HTML and FB2 fillers did (`addImageToPage` of the C++ firmware):
///   centred; one taller than half the page on a page of its own, centred on it if it starts at
///   the top; one that does not fit below the text on the next page; a line of space below.
/// - `Anchor`: binds the id, with the spine of its position, to the page of the next line whose
///   words include the first word after it, or of the next picture placed if a picture comes
///   first, or of the page that a page break or the end ends ([`Paginator::anchor`]), with the
///   position of that word, that picture, or that event. The first anchor of an id counts. When
///   [`MAX_PENDING_ANCHORS`] anchors wait, one more binds them all to the pages on which they
///   came, at their own positions.
/// - `SpaceBelow`: the bottom inset of the open block from now on.
///
/// The insets of a block ([`paperust_doc::Insets`]) move its lines: `left` and `right` narrow
/// them, `top` comes before the first line laid out, `bottom` after the last line when the block
/// is laid out to its end; after that the block, if it goes on, has no insets.
///
/// Every word is at the position of its run plus its offset in the run (a marker at the position
/// of its event), and never before the word before it; the pieces of a word split by
/// hyphenation keep its position. A page starts at its first word or picture ([`Page::start`]);
/// a chapter (and, with the HTML rules, a part) is placed at the page and the position of its
/// first word or picture ([`Section::pos`], [`Paginator::part_start`]).
///
/// These are the rules of the parsers this paginator replaced (plain text, Markdown, FB2, HTML),
/// kept so that their pages stay the same; see `docs/DOC_IR.md` of the paperust repository.
pub struct Paginator {
    settings: LayoutSettings,
    hyphenator: Hyphenator,
    rtl: bool,
    /// The HTML rules ([`Paginator::with_html_blocks`]).
    html: bool,
    sheet: Sheet,
    /// The style of the open block, with the insets still to come.
    open: Option<Block>,
    /// The block of the last `BlockStart`, until it opens ([`Step::Open`], [`Step::Restyle`]).
    opening: Block,
    /// The words of the open block not on a page yet.
    block: Option<ParsedText>,
    /// The text of the last run, its words from `cursor` on not in the block yet, its style and
    /// its position.
    run: Vec<u8>,
    cursor: u32,
    run_style: Style,
    run_pos: SourcePos,
    /// The position of the last word added to a block: no word comes before it.
    last_word: SourcePos,
    steps: Steps,
    finished: bool,
    error: Option<io::Error>,
    long_blocks: LongBlocks,
    /// The block size at which [`LongBlocks::MovingMark`] lays out the complete lines.
    mark: u32,
    /// The picture of the last [`Event::Image`], until it is placed ([`Step::Picture`]): its
    /// handle and size, apart so that the size packs with the small fields.
    picture: ImageHandle,
    picture_size: (u16, u16),
    picture_pos: SourcePos,
    /// Names the file of a picture on the page.
    image_names: Option<Box<ImageNames>>,
    /// A chapter started ([`Event::ChapterStart`]) and waits to learn its page.
    chapter_start: bool,
    /// The words of runs name the last chapter ([`Event::TitleStart`]).
    naming: bool,
    /// The last `Chapter` was past [`MAX_SECTIONS`]: the title that follows names nothing.
    chapter_dropped: bool,
    /// Pages emitted since the start of the document.
    pages: u32,
    /// The page and position of the first line of the open block, once it has one.
    block_first: Option<Placed>,
    /// The title of the chapter the open block starts, until its first line is placed.
    chapter: Option<String>,
    sections: Vec<Section>,
    /// The chapters from this index on wait for the position of their first word or picture.
    waiting_sections: Option<usize>,
    /// The parts from this index on wait so too ([`Anchors::part_starts`]).
    waiting_parts: Option<usize>,
    /// Anchors and parts, once an anchor came or with the HTML rules.
    anchors: Option<Box<Anchors>>,
    /// The spine of the last event taken: the part a page break ends.
    part: u16,
    /// With the HTML rules: the part has events and its last page is not emitted yet.
    part_open: bool,
    /// Lines of the open block laid out past the page limit.
    overflow: Overflow,
}

impl Paginator {
    pub fn new(settings: LayoutSettings) -> Self {
        Self {
            settings,
            hyphenator: Hyphenator::new(),
            rtl: false,
            html: false,
            sheet: Sheet::default(),
            open: None,
            opening: Block::PARAGRAPH,
            block: None,
            run: Vec::new(),
            cursor: 0,
            run_style: Style::Regular,
            run_pos: SourcePos::START,
            last_word: SourcePos::START,
            steps: Steps::EMPTY,
            finished: false,
            error: None,
            long_blocks: LongBlocks::Cut,
            mark: MARK,
            picture: ImageHandle(0),
            picture_size: (0, 0),
            picture_pos: SourcePos::START,
            image_names: None,
            chapter_start: false,
            naming: false,
            chapter_dropped: false,
            pages: 0,
            block_first: None,
            chapter: None,
            sections: Vec::new(),
            waiting_sections: None,
            waiting_parts: None,
            anchors: None,
            part: 0,
            part_open: false,
            overflow: Overflow::default(),
        }
    }

    /// The rules of HTML, as its filler before the paginator had them:
    /// - a `BlockStart` while the open block has no words waiting gives that block the new style
    ///   and insets instead of closing it: its first line is not indented again if it was;
    /// - an `Image` lays out the open block to its end, with the paragraph spacing, and the block
    ///   goes on after the picture;
    /// - a `PageBreak` ends a part of the book (an HTML document, a file of an EPUB book): its
    ///   page is emitted even when it is empty, the anchors still waiting are bound to it, and
    ///   [`Paginator::parts_done`] counts it. The end of the events ends the last part so too.
    ///   The first event of each spine starts its part ([`Paginator::part_start`]);
    /// - the line breaking of a block runs to its end when the page limit comes in the middle of
    ///   it; the lines past the limit wait for the next batch, so that the pages do not depend on
    ///   the batch size.
    pub fn with_html_blocks(mut self) -> Self {
        self.html = true;
        self.overflow.enabled = true;
        self
    }

    /// Lays out blocks longer than [`MAX_WORDS_PER_BLOCK`] words by `rule`.
    pub fn with_long_blocks(mut self, rule: LongBlocks) -> Self {
        self.long_blocks = rule;
        self
    }

    /// Names the file a page shows for a picture: the `path` of its [`PageElement::Image`].
    /// Without it the path is the handle in 16 hexadecimal digits.
    pub fn with_image_names(mut self, names: impl Fn(ImageHandle) -> String + 'static) -> Self {
        self.image_names = Some(Box::new(names));
        self
    }

    /// The chapters so far, with the pages of their first lines counted from the start of the
    /// document. The position of a chapter is known once its first word or picture is placed
    /// (at the end of the document, where nothing follows it, the end); until then it is
    /// [`SourcePos::START`].
    pub fn sections(&self) -> &[Section] {
        &self.sections
    }

    /// The page of the anchor `id` in the file `spine` and the position of what follows it, once
    /// they are known ([`Event::Anchor`]).
    pub fn anchor(&self, spine: u16, id: &str) -> Option<Placed> {
        self.anchors.as_ref()?.find(spine, id)
    }

    /// The first page of the part `spine` and the position of its first word or picture
    /// ([`Paginator::with_html_blocks`]), once the paginator placed something of it, or of a
    /// part after it. The first part starts the book: page 0 at [`SourcePos::START`].
    pub fn part_start(&self, spine: u16) -> Option<Placed> {
        // The first part starts the book; the record of parts is made when a second one comes.
        if spine == 0 && self.html {
            return Some(Placed { page: 0, pos: SourcePos::START });
        }
        if self.waiting_parts.is_some_and(|from| usize::from(spine) >= from) {
            return None;
        }
        self.anchors.as_ref()?.part_starts.get(usize::from(spine)).copied()
    }

    /// The start of the last page emitted ([`Page::start`]); [`SourcePos::START`] before the
    /// first.
    pub fn last_page_start(&self) -> SourcePos {
        self.sheet.floor
    }

    /// The parts before this spine are laid out to their end ([`Paginator::with_html_blocks`]):
    /// their anchors are bound.
    pub fn parts_done(&self) -> u16 {
        let done = self.anchors.as_ref().map_or(0, |anchors| anchors.parts_done);
        // The end of the events ends the part they were in.
        if self.finished && self.html { done.max(self.part.saturating_add(1)) } else { done }
    }

    /// The settings the pages are laid out by.
    pub fn settings(&self) -> &LayoutSettings {
        &self.settings
    }

    /// The pages emitted so far.
    pub fn page_count(&self) -> u32 {
        self.pages
    }

    /// True once the last page is emitted.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// The error of the source that stopped the last [`Paginator::paginate`] call, if one did. A
    /// source that stopped because `should_abort` said so (an error of kind `Interrupted`) is
    /// an abort, not an error, and leaves none.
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
        // A run whose words are all in the block is not needed until the next.
        if !self.steps.need_run() {
            self.run = Vec::new();
        }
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
            line_height: self.settings.line_height(measure.line_height()),
            viewport_height: i32::from(self.settings.viewport_height),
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
            match source.next_event_or_abort(should_abort) {
                Err(error) => {
                    if error.kind() != io::ErrorKind::Interrupted {
                        self.error = Some(error);
                    }
                    break false;
                }
                Ok(None) => {
                    self.start_waiting_chapter(batch.total);
                    self.steps.extend([Step::Drain, Step::Finish]);
                }
                Ok(Some(located)) => {
                    soft_breaks += u32::from(matches!(located.event, Event::SoftBreak));
                    self.take(located.event, located.pos, batch.total);
                }
            }
        };
        self.pages = batch.total;
        self.settle(self.finished);
        ok
    }

    /// Chapters (`sections_from`) and parts (`parts_from`) start here: they wait for the
    /// position of the next word or picture placed.
    fn wait_for_content(&mut self, sections_from: Option<usize>, parts_from: Option<usize>) {
        self.settle(false);
        self.sheet.placed = None;
        self.waiting_sections = self.waiting_sections.or(sections_from);
        self.waiting_parts = self.waiting_parts.or(parts_from);
    }

    /// Gives the chapters and parts that wait the position of the first word or picture placed
    /// since they started; at the `end` of the document, where nothing followed them, the
    /// position of the end.
    fn settle(&mut self, end: bool) {
        let pos = match self.sheet.placed {
            Some(pos) => pos,
            None if end => self.sheet.last.max(self.sheet.floor),
            None => return,
        };
        if let Some(from) = self.waiting_sections.take() {
            for section in self.sections.iter_mut().skip(from) {
                section.pos = pos;
            }
        }
        if let Some(from) = self.waiting_parts.take()
            && let Some(anchors) = self.anchors.as_mut()
        {
            for part in anchors.part_starts.iter_mut().skip(from) {
                part.pos = pos;
            }
        }
    }

    /// Turns an event into steps, or applies it at once when it places nothing. `page` is the page
    /// being filled: the queue is empty when an event is taken.
    fn take(&mut self, event: Event, pos: SourcePos, page: u32) {
        if !matches!(event, Event::PageBreak) {
            self.start_waiting_chapter(page);
        }
        self.sheet.last = pos;
        self.part = pos.spine;
        if self.html {
            self.part_open |= !matches!(event, Event::Language(_) | Event::PageBreak);
            if pos.spine > 0 {
                let added = self.anchors.get_or_insert_default().reach_part(pos.spine, page);
                if added.is_some() {
                    self.wait_for_content(None, added);
                }
            }
        }
        match event {
            Event::Language(tag) => {
                if self.settings.hyphenation {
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
                self.opening = block;
                if self.html && self.open.is_some() && self.block.as_ref().is_none_or(ParsedText::is_empty) {
                    self.steps.push_back(Step::Restyle);
                } else {
                    self.end_block();
                    self.steps.push_back(Step::Open);
                }
            }
            // `glue` is not followed yet: words of mixed style are two words, as HTML lays
            // them out today.
            Event::Run { text, style, glue: _ } => {
                debug_assert!(text.len() <= MAX_RUN_BYTES, "a run of {} bytes", text.len());
                if self.open.is_none() {
                    self.opening = Block::PARAGRAPH;
                    self.steps.push_back(Step::Open);
                }
                self.run.clear();
                self.run.extend_from_slice(text);
                self.cursor = 0;
                self.run_style = font_style(style);
                self.run_pos = pos;
                self.steps.push_back(Step::Words);
                // The words name the chapter that waits for its first line, or the last one.
                let title = match self.chapter.as_mut() {
                    Some(waiting) => Some(waiting),
                    None => self.sections.last_mut().map(|section| &mut section.title),
                };
                if self.naming
                    && let Some(title) = title
                {
                    let mut cursor = 0;
                    while let Some((start, end)) = next_word(text, cursor) {
                        push_title_word(title, &text[start..end]);
                        cursor = end;
                    }
                }
            }
            Event::LineBreak => {
                if self.open.is_some() {
                    self.steps.extend([Step::Drain, Step::Continue]);
                }
            }
            Event::SoftBreak => {
                let limit = match self.long_blocks {
                    LongBlocks::KeepLastLine => MAX_WORDS_PER_BLOCK,
                    LongBlocks::MarkAtSoftBreak => self.mark as usize,
                    LongBlocks::Cut | LongBlocks::MovingMark => usize::MAX,
                };
                if self.block.as_ref().is_some_and(|block| block.len() >= limit) {
                    self.steps.push_back(Step::Keep);
                }
            }
            Event::SpaceBelow(bottom) => {
                if let Some(open) = self.open.as_mut() {
                    open.insets.bottom = bottom;
                }
            }
            Event::Chapter(title) => {
                if self.open.is_some() {
                    match self.block_first {
                        Some(first) => {
                            // A chapter past the cap is not named either.
                            self.chapter_dropped = !self.add_section(first, title.to_string());
                            self.naming &= !self.chapter_dropped;
                        }
                        None => (self.chapter, self.chapter_dropped) = (Some(title.to_string()), false),
                    }
                }
            }
            Event::ChapterStart => (self.chapter_start, self.chapter_dropped) = (true, false),
            Event::TitleStart => {
                self.naming = match &self.chapter {
                    Some(waiting) => waiting.is_empty(),
                    // The words of a chapter past the cap name no other.
                    None if std::mem::take(&mut self.chapter_dropped) => false,
                    None => self.sections.last().is_some_and(|section| section.title.is_empty()),
                }
            }
            Event::TitleEnd => self.naming = false,
            Event::Marker { text, style } => {
                debug_assert!(text.len() <= MAX_RUN_BYTES, "a marker of {} bytes", text.len());
                if self.open.is_none() {
                    self.opening = Block::PARAGRAPH;
                    self.steps.push_back(Step::Open);
                }
                self.run.clear();
                self.run.extend_from_slice(text);
                self.cursor = 0;
                self.run_style = font_style(style);
                self.run_pos = pos;
                self.steps.push_back(Step::Marker);
            }
            Event::EmptyLine => {
                self.break_block();
                self.steps.push_back(Step::Gap);
            }
            Event::Image(image) => {
                if !self.html {
                    self.break_block();
                } else if self.open.is_some() && self.block.as_ref().is_some_and(|block| !block.is_empty()) {
                    // The paragraph before the picture ends; the block goes on after it.
                    self.steps.extend([Step::Drain, Step::Spacing]);
                }
                (self.picture, self.picture_size, self.picture_pos) = (image.handle, (image.width, image.height), pos);
                self.steps.push_back(Step::Picture);
            }
            Event::PageBreak => self.steps.extend([Step::Drain, Step::PageBreak]),
            Event::BlockEnd => self.end_block(),
            Event::Anchor(id) => self.anchors.get_or_insert_default().defer(pos, id, page),
        }
    }

    /// The steps that lay out the words of the open block so far and go on with it in a fresh
    /// piece, before something that is not a line comes between its lines.
    fn break_block(&mut self) {
        if self.open.is_some() && self.block.as_ref().is_some_and(|block| !block.is_empty()) {
            self.steps.extend([Step::Drain, Step::Continue]);
        }
    }

    /// A chapter that [`Event::ChapterStart`] started starts on `page`, unless the last one does,
    /// at the position of the next word or picture placed.
    fn start_waiting_chapter(&mut self, page: u32) {
        if std::mem::take(&mut self.chapter_start)
            && self.sections.last().is_none_or(|last| last.page != page)
            && self.add_section(Placed { page, pos: SourcePos::START }, String::new())
        {
            self.wait_for_content(Some(self.sections.len() - 1), None);
        }
    }

    /// The file a page shows for a picture.
    fn image_path(&self, handle: ImageHandle) -> String {
        match &self.image_names {
            Some(names) => names(handle),
            None => format!("{:016x}", handle.0),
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

    /// Adds a chapter; false if there are [`MAX_SECTIONS`] already.
    fn add_section(&mut self, Placed { page, pos }: Placed, title: String) -> bool {
        let room = self.sections.len() < MAX_SECTIONS;
        if room {
            self.sections.push(Section { page, pos, title });
        }
        room
    }

    /// The position of the next word of the run, `offset` bytes into it: never before the word
    /// before.
    fn word_pos(&mut self, offset: usize) -> SourcePos {
        let offset = u32::try_from(offset).unwrap_or(u32::MAX);
        let pos = SourcePos::new(self.run_pos.spine, self.run_pos.byte.saturating_add(offset)).max(self.last_word);
        self.last_word = pos;
        pos
    }

    fn block_style(&self, align: Align) -> BlockStyle {
        match align {
            Align::Default => self.settings.paragraph_alignment,
            Align::Left => BlockStyle::Left,
            Align::Center => BlockStyle::Center,
            Align::Right => BlockStyle::Right,
            Align::Justify => BlockStyle::Justified,
        }
    }

    fn new_block(&self, block: Block) -> ParsedText {
        ParsedText::new(self.block_style(block.align), self.settings.indent_level, self.settings.hyphenation, self.rtl)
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
                Step::Open => {
                    let block = self.opening;
                    self.block = Some(self.new_block(block));
                    self.open = Some(block);
                    (self.block_first, self.chapter) = (None, None);
                    self.mark = MARK;
                }
                Step::Restyle => {
                    let block = self.opening;
                    let style = self.block_style(block.align);
                    match self.block.as_mut() {
                        Some(text) => text.set_style(style),
                        None => self.block = Some(self.new_block(block)),
                    }
                    self.open = Some(block);
                    (self.block_first, self.chapter) = (None, None);
                }
                Step::Words => {
                    let open = *self.open.get_or_insert(Block::PARAGRAPH);
                    if self.block.is_none() {
                        self.block = Some(self.new_block(open));
                    }
                    while let Some((start, end)) = next_word(&self.run, self.cursor as usize) {
                        let pos = self.word_pos(start);
                        let Some(block) = self.block.as_mut() else { break };
                        // A run of one word, as plain text gives, moves into the block whole.
                        let word = if (start, end) == (0, self.run.len()) {
                            std::mem::take(&mut self.run)
                        } else {
                            self.run[start..end].to_vec()
                        };
                        if let Some(anchors) = self.anchors.as_deref_mut() {
                            anchors.note_word(pos);
                        }
                        block.add_word(word, self.run_style, pos);
                        // A run is at most `MAX_RUN_BYTES` long.
                        self.cursor = u32::try_from(end).unwrap_or(u32::MAX);
                        // `Cut` goes on in a fresh piece; `MovingMark` keeps the block.
                        let (layout, fresh_piece) = match self.long_blocks {
                            LongBlocks::Cut if block.len() >= MAX_WORDS_PER_BLOCK => (Step::Drain, true),
                            LongBlocks::MovingMark if block.len() >= self.mark as usize => (Step::Keep, false),
                            _ => continue,
                        };
                        if next_word(&self.run, end).is_some() {
                            self.steps.push_front(Step::Words);
                        }
                        if fresh_piece {
                            self.steps.push_front(Step::Continue);
                        }
                        self.steps.push_front(layout);
                        break;
                    }
                }
                Step::Marker => {
                    let open = *self.open.get_or_insert(Block::PARAGRAPH);
                    if self.block.is_none() {
                        self.block = Some(self.new_block(open));
                    }
                    let pos = self.word_pos(0);
                    if let Some(block) = self.block.as_mut() {
                        if let Some(anchors) = self.anchors.as_deref_mut() {
                            anchors.note_word(pos);
                        }
                        block.add_word(std::mem::take(&mut self.run), self.run_style, pos);
                    }
                }
                Step::Drain | Step::Keep => {
                    let Some(block) = self.block.as_mut() else { continue };
                    let had_words = !block.is_empty() || !self.overflow.lines.is_empty();
                    let mut insets = self.open.map_or(Insets::ZERO, |open| open.insets);
                    if had_words {
                        // The space above the block comes once, before its first line laid out.
                        self.sheet.y += i32::from(std::mem::take(&mut insets.top));
                    }
                    let viewport_width = self.settings.viewport_width;
                    let inset = u32::from(insets.left) + u32::from(insets.right);
                    let width = u16::try_from(inset).ok().and_then(|inset| viewport_width.checked_sub(inset));
                    let hyphenator = self.hyphenator;
                    let context = LayoutContext {
                        measure,
                        hyphenator: &hyphenator,
                        // Insets wider than the page leave its width, as the HTML filler did.
                        viewport_width: width.filter(|width| *width > 0).unwrap_or(viewport_width),
                    };
                    let whole = matches!(step, Step::Drain);
                    let placing = Placing {
                        sheet: &mut self.sheet,
                        batch,
                        // The HTML filler kept the left inset in 16 bits.
                        x: insets.left as i16,
                        first_line: &mut self.block_first,
                        anchors: self.anchors.as_deref_mut(),
                    };
                    let drained = drain(block, &mut self.overflow, whole, &context, placing, should_abort);
                    let (left, waiting) = (!block.is_empty() || !self.overflow.lines.is_empty(), block.len());
                    if whole && had_words && !left {
                        // The space below the block; what goes on of it has no insets.
                        self.sheet.y += i32::from(insets.bottom);
                        insets = Insets::ZERO;
                        self.mark = MARK;
                    }
                    if let Some(open) = self.open.as_mut() {
                        open.insets = insets;
                    }
                    if let Some(first) = self.block_first
                        && let Some(title) = self.chapter.take()
                        && !self.add_section(first, title)
                    {
                        // A chapter past the cap is not named either.
                        self.naming = false;
                    }
                    // The block's line breaking ran to its end, and its lines are on pages.
                    let done = if self.html {
                        self.overflow.lines.is_empty() && (self.overflow.complete || !left)
                    } else {
                        !left
                    };
                    let laid_out =
                        matches!(drained, Drained::Done) || (self.html && done && matches!(drained, Drained::Full));
                    if laid_out
                        && matches!(self.long_blocks, LongBlocks::MovingMark | LongBlocks::MarkAtSoftBreak)
                        && !whole
                    {
                        // The last line waits; the next layout comes when the block has a
                        // window's worth of words more, or the last line alone is that long.
                        self.mark = if waiting >= MAX_WORDS_PER_BLOCK {
                            u32::try_from(waiting).map_or(u32::MAX, |waiting| waiting.saturating_add(MARK))
                        } else {
                            MARK
                        };
                    }
                    match drained {
                        Drained::Done => {}
                        Drained::Full => {
                            if !done {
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
                        self.mark = MARK;
                    }
                }
                Step::Spacing => self.sheet.y += self.settings.paragraph_spacing(batch.line_height),
                Step::Gap => self.sheet.y += batch.line_height,
                Step::Picture => {
                    let (width, height) = self.picture_size;
                    let image = Image { handle: self.picture, width, height };
                    if !self.place_picture(image, batch) {
                        self.steps.push_front(Step::Picture);
                        return Outcome::Full;
                    }
                    // A tall picture ends its page; the text goes on on the next.
                    if i32::from(image.height) > batch.viewport_height / 2 && !batch.complete_page(&mut self.sheet) {
                        return Outcome::Full;
                    }
                }
                Step::Close => {
                    self.open = None;
                    self.block = None;
                    (self.block_first, self.chapter) = (None, None);
                }
                Step::PageBreak => {
                    if self.html {
                        // The end of a part: its last page, even an empty one.
                        let anchors = self.anchors.get_or_insert_default();
                        anchors.bind_all(batch.total, self.sheet.last);
                        anchors.parts_done = anchors.parts_done.max(self.part.saturating_add(1));
                        self.part_open = false;
                    }
                    let within_limit = if self.sheet.page.elements.is_empty() && !self.html {
                        self.sheet.y = 0;
                        true
                    } else {
                        batch.complete_page(&mut self.sheet)
                    };
                    self.start_waiting_chapter(batch.total);
                    if !within_limit {
                        return Outcome::Full;
                    }
                }
                Step::Finish => {
                    if let Some(anchors) = self.anchors.as_mut() {
                        anchors.bind_all(batch.total, self.sheet.last);
                    }
                    // The last part ends with its last page, even an empty one.
                    if !self.sheet.page.elements.is_empty() || self.part_open {
                        self.part_open = false;
                        (batch.on_page)(self.sheet.take_page());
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

impl Paginator {
    /// Puts a picture on the page, or on the next if it does not fit below the text or is taller
    /// than half the page and the page has text. Returns false, with the picture not placed,
    /// when that next page is beyond the page limit; the page before is emitted and the picture
    /// goes at the top of the next batch's first page.
    fn place_picture(&mut self, image: Image, batch: &mut Batch) -> bool {
        let height = i32::from(image.height);
        let tall = height > batch.viewport_height / 2;
        let sheet = &mut self.sheet;
        // A sink converts pictures to fit the page, so one new page is always enough.
        if ((tall && sheet.y > 0) || sheet.y + height > batch.viewport_height) && !batch.complete_page(sheet) {
            return false;
        }
        let x = ((i32::from(self.settings.viewport_width) - i32::from(image.width)) / 2).max(0);
        let mut y = self.sheet.y;
        if tall && y == 0 && height < batch.viewport_height {
            y = (batch.viewport_height - height) / 2;
        }
        let path = self.image_path(image.handle);
        let element = PageElement::Image { path, x: x as i16, y: y as i16, width: image.width, height: image.height };
        let pos = self.sheet.push(element, self.picture_pos);
        if let Some(anchors) = self.anchors.as_mut() {
            anchors.bind_picture(batch.total, pos);
        }
        self.sheet.y = y + height + batch.line_height;
        true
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
    pub fn new(source: S, settings: LayoutSettings) -> Self {
        Self { source, paginator: Paginator::new(settings) }
    }

    /// Lays out blocks longer than [`MAX_WORDS_PER_BLOCK`] words by `rule`.
    pub fn with_long_blocks(mut self, rule: LongBlocks) -> Self {
        self.paginator = self.paginator.with_long_blocks(rule);
        self
    }

    /// Names the file a page shows for a picture; see [`Paginator::with_image_names`].
    pub fn with_image_names(mut self, names: impl Fn(ImageHandle) -> String + 'static) -> Self {
        self.paginator = self.paginator.with_image_names(names);
        self
    }

    /// The rules of HTML; see [`Paginator::with_html_blocks`].
    pub fn with_html_blocks(mut self) -> Self {
        self.paginator = self.paginator.with_html_blocks();
        self
    }

    /// The source.
    pub fn source(&self) -> &S {
        &self.source
    }

    /// The source, to change what it is given (not its place in the stream).
    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    /// The paginator, for what it learned of the document.
    pub fn paginator(&self) -> &Paginator {
        &self.paginator
    }

    /// The error of the source that stopped the last batch, if one did; an abort leaves none.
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
