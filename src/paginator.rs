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

use std::cell::Cell as Flag;
use std::io;
use std::ops::RangeInclusive;
use std::sync::Arc;

use paperust_doc::{
    Align, Baseline, Block, Cell, Direction, Event, EventSource, Image, ImageHandle, InlineStyle, Insets, Link,
    MAX_RUN_BYTES, NoteId, Role, SourcePos,
};
use paperust_fonts::Style;
use paperust_hyphen::{Hyphenator, PatternFile};

use crate::config::{LayoutSettings, Typesetting, heading_size, line_height_scale};
use crate::content::{ContentParser, MAX_SECTIONS, Section, push_title_word};
use crate::measure::{TextMeasure, sized};
use crate::page::{BlockStyle, LinkTarget, Page, PageElement, PageLink, PageNote, TextLine};
use crate::parsed_text::{Face, LayoutContext, LineInfo, MAX_WORDS_PER_BLOCK, ParsedText};

mod table;

pub use table::{MAX_TABLE_CELLS, MAX_TABLE_COLUMNS, MAX_TABLE_TEXT, MAX_TABLE_WORDS};

/// The most heading lines that go to the next page with the block after them
/// ([`Typesetting::keep_with_next`]): more are text in a heading block, such as a heading left
/// open by broken markup, which would empty the page.
const MAX_KEPT_HEADING_LINES: usize = 4;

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

/// Most note bodies found in one batch for the index of the notes ([`Paginator::with_note_index`]):
/// the batch ends when it holds that many, so that the notes of a book of thousands of them, which
/// come without a page between them (the notes body of an FB2 book), are taken a few at a time.
pub const MAX_NOTES_PER_BATCH: usize = 64;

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
    /// Ends the page if anything is on it, and starts the next line at its top, for a block
    /// that starts a page ([`Block::break_before`]); unlike [`Step::PageBreak`] it ends no part.
    Break,
    /// Emits the last page and ends the document.
    Finish,
    /// Lays out what the table kept: its complete rows, or all of it once it ended.
    Table,
    /// Adds the words of the run (or the marker) to the table.
    TableWords,
    /// Starts the cell of the last [`Event::CellStart`] (`Paginator::table_cell`).
    TableCell,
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
        (0..self.len)
            .any(|offset| matches!(self.items[self.index(offset)], Step::Words | Step::Marker | Step::TableWords))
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

/// A line on the page being filled, where the lines from it on can go to the next page together:
/// its index among the elements of the page, the position of its first word and its top.
#[derive(Debug, Clone, Copy)]
struct Cut {
    index: u32,
    pos: SourcePos,
    y: i32,
}

impl Cut {
    fn index(self) -> usize {
        self.index as usize
    }

    /// The same line on the next page, where the lines from `cut` on went.
    fn after(self, cut: Cut) -> Cut {
        Cut { index: self.index - cut.index, pos: self.pos, y: self.y - cut.y }
    }
}

/// What the page being filled knows of its last lines, to keep lines together over a page break
/// ([`Typesetting::widows_orphans`], [`Typesetting::keep_with_next`]). Lines only: a picture
/// forgets it.
#[derive(Debug, Default, Clone, Copy)]
struct Tail {
    /// The first line on this page of the piece of a block that the last line is of, and whether
    /// it is the first line of the piece.
    piece: Option<(Cut, bool)>,
    /// The last line.
    last: Option<Cut>,
    /// The first of the heading lines that end the page, if the last line is of a heading.
    heading: Option<Cut>,
    /// The first of the heading lines right before the first line of the piece, if there are.
    kept: Option<Cut>,
}

impl Tail {
    /// The same tail after the lines from `cut` on went to the next page: what went is there,
    /// what stayed is gone.
    fn after(self, cut: Cut) -> Self {
        let went = |line: Option<Cut>| line.filter(|line| line.index >= cut.index).map(|line| line.after(cut));
        Self {
            piece: self.piece.map(|(piece, here)| {
                if piece.index >= cut.index {
                    (piece.after(cut), here)
                } else {
                    (Cut { index: 0, ..cut.after(cut) }, false)
                }
            }),
            last: went(self.last),
            heading: went(self.heading),
            kept: went(self.kept),
        }
    }
}

/// The lines from the element `from` of the page `page` went to the next page.
#[derive(Debug, Clone, Copy)]
struct Moved {
    page: u32,
    from: u32,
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
    tail: Tail,
}

impl Sheet {
    /// Puts a line or a picture at `pos` on the page; the first one gives the page its start,
    /// never before the start of the page before.
    fn push(&mut self, element: PageElement, pos: SourcePos) {
        if self.page.elements.len() == self.page.repeats.len() {
            self.page.start = pos.max(self.floor);
        }
        if matches!(element, PageElement::Image { .. }) {
            self.tail = Tail::default();
        }
        self.page.elements.push(element);
    }

    /// Puts a line that repeats words shown before on the page ([`Page::repeats`]): it gives
    /// the page no start.
    fn push_repeat(&mut self, element: PageElement) {
        if let Ok(index) = u16::try_from(self.page.elements.len()) {
            self.page.repeats.push(index);
            self.page.elements.push(element);
        }
    }

    /// Takes the page to emit, with its start.
    fn take_page(&mut self) -> Page {
        if self.page.elements.len() == self.page.repeats.len() {
            self.page.start = self.last.max(self.floor);
        }
        self.floor = self.page.start;
        self.tail = Tail::default();
        std::mem::take(&mut self.page)
    }

    /// Notes the line just put at `index` on the page, a line of a heading if `heading`.
    fn note_line(&mut self, index: usize, info: &LineInfo, y: i32, heading: bool) {
        let cut = Cut { index: u32::try_from(index).unwrap_or(u32::MAX), pos: *info.words.start(), y };
        if info.first || self.tail.piece.is_none() {
            self.tail.piece = Some((cut, info.first));
            self.tail.kept = self.tail.heading.filter(|_| info.first);
        }
        self.tail.last = Some(cut);
        self.tail.heading = if heading { Some(self.tail.heading.unwrap_or(cut)) } else { None };
    }

    /// Where the lines go to the next page together when the line `info` does not fit on this
    /// one: none to go, or the first of them. What goes and that line must fit on the next
    /// page, and something must stay on this one.
    fn cut(&self, info: &LineInfo, rules: Typesetting, line_height: i32, height: i32) -> Option<Cut> {
        let len = self.page.elements.len();
        let at = |cut: Option<Cut>| cut.map_or(len, Cut::index);
        let mut cut = None;
        // The line continues the piece of the last line.
        if rules.widows_orphans
            && !info.first
            && let Some((piece, here)) = self.tail.piece
        {
            // A widow: the last line of a piece takes the line before it along.
            if info.last {
                cut = self.tail.last;
            }
            // An orphan: the first line of a piece does not stay behind alone.
            if here && at(cut) - piece.index() < 2 {
                cut = Some(piece);
            }
        }
        if rules.keep_with_next {
            let few = |from: Cut, to: usize| to - from.index() <= MAX_KEPT_HEADING_LINES;
            if info.first {
                // The first line of a block after headings: they go with it.
                cut = self.tail.heading.filter(|heading| few(*heading, len)).or(cut);
            } else if let (Some(went), Some((piece, true)), Some(kept)) = (cut, self.tail.piece, self.tail.kept)
                && went.index == piece.index
                && few(kept, piece.index())
            {
                // The first line of a block after headings goes: they go too.
                cut = Some(kept);
            }
        }
        let cut = cut.filter(|cut| cut.index > 0)?;
        (self.y - cut.y + line_height <= height).then_some(cut)
    }

    /// Puts the lines `carried` from `cut` on, which left the page before, at the top of this
    /// fresh one, and the tail of the page before with them; `y` was the next line's place there.
    fn carry(&mut self, cut: Cut, carried: Carried, tail: Tail, y: i32) {
        let Carried { elements, mut notes, mut links } = carried;
        self.page.elements = elements;
        let first = u16::try_from(cut.index()).unwrap_or(u16::MAX);
        notes.iter_mut().for_each(|note| note.line = note.line.saturating_sub(first));
        links.iter_mut().for_each(|link| link.line = link.line.saturating_sub(first));
        self.page.notes = notes;
        self.page.links = links;
        for element in &mut self.page.elements {
            if let PageElement::Line { y, .. } = element {
                *y -= cut.y as i16;
            }
        }
        self.page.start = cut.pos.max(self.floor);
        self.y = y - cut.y;
        self.tail = tail.after(cut);
    }
}

/// The lines that leave a full page for the next one, with their references and links.
struct Carried {
    elements: Vec<PageElement>,
    notes: Vec<PageNote>,
    links: Vec<PageLink>,
}

/// Names the file of a picture by the handle its image sink gave it.
type ImageNames = dyn Fn(ImageHandle) -> String + Send;

/// Finds the pattern file of a language tag that is not built in
/// ([`Paginator::with_pattern_files`]).
type PatternFiles = dyn FnMut(&str) -> Option<Arc<PatternFile>> + Send;

/// What one `paginate` call needs to place lines.
struct Batch<'a> {
    on_page: &'a mut dyn FnMut(Page),
    max_pages: u32,
    created: u32,
    /// Pages emitted since the start of the document.
    total: u32,
    line_height: i32,
    /// The factor of the settings on the line height of the font.
    line_compression: f32,
    viewport_height: i32,
    typesetting: Typesetting,
}

impl Batch<'_> {
    /// The height of a line of a font of `font_line_height`, by the settings.
    fn settings_line_height(&self, font_line_height: i32) -> i32 {
        (font_line_height as f32 * self.line_compression) as i32
    }
}

/// Where a line goes across and how tall it is, and whether it is of a heading.
#[derive(Clone, Copy)]
struct LineAt {
    x: i16,
    height: i32,
    heading: bool,
}

/// How a line was put on a page.
struct Placed {
    /// False when the page limit of the batch is reached; the line is then already on the next
    /// page.
    within_limit: bool,
    /// Lines that went to the next page with it.
    moved: Option<Moved>,
}

impl Batch<'_> {
    /// Adds a line, of a heading if `heading`, starting a new page when the current one is full,
    /// and taking lines of the page before along to keep them with it
    /// ([`Typesetting::widows_orphans`], [`Typesetting::keep_with_next`]).
    fn add_line(&mut self, sheet: &mut Sheet, line: TextLine, info: &LineInfo, at: LineAt) -> Placed {
        let LineAt { x, height, heading } = at;
        let mut placed = Placed { within_limit: true, moved: None };
        if sheet.y + height > self.viewport_height {
            let cut = sheet.cut(info, self.typesetting, height, self.viewport_height);
            placed = self.next_page(sheet, cut);
        }
        let (index, y) = (sheet.page.elements.len(), sheet.y);
        sheet.push(PageElement::Line { line, x, y: y as i16 }, *info.words.start());
        if let (Ok(line), Some(marks)) = (u16::try_from(index), info.marks.as_deref()) {
            sheet.page.notes.extend(marks.notes.iter().map(|&(word, note)| PageNote { line, word, note }));
            let links = marks.links.iter().map(|(first, last, target)| PageLink {
                line,
                first: *first,
                last: *last,
                target: target.clone(),
            });
            sheet.page.links.extend(links);
        }
        sheet.note_line(index, info, y, heading);
        sheet.y += height;
        placed
    }

    /// Emits the page and starts the next, with the lines from `cut` on, which go to it.
    fn next_page(&mut self, sheet: &mut Sheet, cut: Option<Cut>) -> Placed {
        let (tail, y) = (sheet.tail, sheet.y);
        // The fresh page gets a vector as large as the full one, so that filling it does not grow
        // it from the few lines carried.
        let carried = cut.map(|cut| {
            let elements = &mut sheet.page.elements;
            let mut carried = Vec::with_capacity(elements.capacity());
            carried.extend(elements.drain(cut.index()..));
            // The references and links of the lines carried go with them.
            let notes = &mut sheet.page.notes;
            let first = notes.partition_point(|note| usize::from(note.line) < cut.index());
            let notes = notes.split_off(first);
            let links = &mut sheet.page.links;
            let first = links.partition_point(|link| usize::from(link.line) < cut.index());
            Carried { elements: carried, notes, links: links.split_off(first) }
        });
        let mut placed = Placed { within_limit: self.complete_page(sheet), moved: None };
        if let (Some(cut), Some(carried)) = (cut, carried) {
            sheet.carry(cut, carried, tail, y);
            placed.moved = Some(Moved { page: self.total - 1, from: cut.index });
        }
        placed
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
/// the lines, whether they are of a heading, and the page of the block's first line and the
/// anchors to bind, which the lines set.
struct Placing<'a, 'b> {
    sheet: &'a mut Sheet,
    batch: &'a mut Batch<'b>,
    x: i16,
    heading: bool,
    /// The size step of the block, and its line height in percent of its font's
    /// ([`crate::config::line_height_scale`]).
    size: i8,
    line_scale: u16,
    first_page: &'a mut Option<BlockPage>,
    anchors: Option<&'a mut Anchors>,
    chapters: &'a mut Chapters,
}

/// The page of the first line of a block, and the index of that line on its page.
#[derive(Debug, Clone, Copy)]
struct BlockPage {
    page: u32,
    index: u32,
}

impl BlockPage {
    /// The page of the line after the lines of a page went to the next.
    fn moved(self, moved: Moved) -> Self {
        if self.page == moved.page && self.index >= moved.from {
            Self { page: self.page + 1, index: self.index - moved.from }
        } else {
            self
        }
    }
}

/// The chapters, and the lines of the page being filled on whose page each of the last starts,
/// so that they go with a line to the next page.
#[derive(Default)]
struct Chapters {
    sections: Vec<Section>,
    /// For a chapter of the page being filled: its index in `sections` and where it starts.
    marks: Vec<(u32, BlockPage)>,
}

impl Chapters {
    /// Adds a chapter that starts at the element `at.index` of its page; false if there are
    /// [`MAX_SECTIONS`] already.
    fn add(&mut self, at: BlockPage, title: String) -> bool {
        let room = self.sections.len() < MAX_SECTIONS;
        if room {
            self.marks.retain(|(_, mark)| mark.page >= at.page);
            self.marks.push((self.sections.len() as u32, at));
            self.sections.push(Section { page: at.page, title });
        }
        room
    }

    fn moved(&mut self, moved: Moved) {
        for (section, at) in &mut self.marks {
            *at = at.moved(moved);
            if let Some(section) = self.sections.get_mut(*section as usize) {
                section.page = at.page;
            }
        }
    }
}

/// A line with where it is in its block.
type SpannedLine = (TextLine, LineInfo);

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
/// next page. `first_page` gets the page of the first line placed, if it has none yet.
fn drain(
    block: &mut ParsedText,
    overflow: &mut Overflow,
    include_last_line: bool,
    context: &LayoutContext,
    placing: Placing,
    should_abort: &mut dyn FnMut() -> bool,
) -> Drained {
    let Placing { sheet, batch, x, heading, size, line_scale, first_page, mut anchors, chapters } = placing;
    let within_limit = Flag::new(true);
    let mut place = |line: TextLine, info: LineInfo, overflow: &mut Vec<SpannedLine>| {
        if !within_limit.get() {
            overflow.push((line, info));
            return;
        }
        let height = line_height(&line, context.measure, batch, size, line_scale);
        let placed = batch.add_line(sheet, line, &info, LineAt { x, height, heading });
        if !placed.within_limit {
            within_limit.set(false);
        }
        if let Some(moved) = placed.moved {
            *first_page = first_page.map(|at| at.moved(moved));
            chapters.moved(moved);
            if let Some(anchors) = anchors.as_deref_mut() {
                anchors.moved(moved);
            }
        }
        let at = BlockPage { page: batch.total, index: sheet.page.elements.len() as u32 - 1 };
        first_page.get_or_insert(at);
        if let Some(anchors) = anchors.as_deref_mut() {
            anchors.bind_line(&info.words, at);
        }
    };
    if !overflow.lines.is_empty() {
        while within_limit.get()
            && let Some((line, info)) = overflow.lines.pop()
        {
            place(line, info, &mut Vec::new());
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
        &mut |line, info| place(line, info, lines),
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

/// The height of a line: the line height of the largest size among the block's (`size`) and
/// its words', at the line spacing of the settings, and of the block (`scale`, in percent).
fn line_height(line: &TextLine, measure: &dyn TextMeasure, batch: &Batch, size: i8, scale: u16) -> i32 {
    let largest = line.words.iter().map(|word| word.size).max().map_or(size, |largest| largest.max(size));
    let height = if largest == 0 {
        batch.line_height
    } else {
        batch.settings_line_height(sized(measure, largest).line_height())
    };
    if scale == 100 { height } else { (i64::from(height) * i64::from(scale) / 100) as i32 }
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
    /// The page on which the anchor came, for an anchor that waits too long.
    fallback: u32,
}

/// An anchor id as it is kept: its 64-bit FNV-1a hash. Ids are compared within one file of the
/// book, where a collision of two that something refers to is not to be expected.
fn id_hash(id: &str) -> u64 {
    id.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3))
}

/// Anchors and parts ([`Paginator::anchor_page`], [`Paginator::part_start`]).
#[derive(Default)]
struct Anchors {
    /// Anchors with their pages: the spine of their position, the [`id_hash`] of their id, their
    /// page.
    bound: Vec<(u16, u64, u32)>,
    pending: Vec<PendingAnchor>,
    /// The first page of each part reached so far, by spine ([`Paginator::with_html_blocks`]).
    part_starts: Vec<u32>,
    /// The parts before this spine are laid out to their end.
    parts_done: u16,
    /// For the anchors bound to a line of the page being filled: the index in `bound` and the
    /// line.
    lines: Vec<(u32, BlockPage)>,
}

impl Anchors {
    fn page(&self, spine: u16, id: &str) -> Option<u32> {
        self.page_of(spine, id_hash(id))
    }

    fn page_of(&self, spine: u16, id: u64) -> Option<u32> {
        self.bound.iter().find(|(at, bound, _)| *at == spine && *bound == id).map(|(.., page)| *page)
    }

    /// An anchor comes while `page` is being filled.
    fn defer(&mut self, spine: u16, id: &str, page: u32) {
        if id.is_empty() {
            return;
        }
        let id = id_hash(id);
        if self.page_of(spine, id).is_some()
            || self.pending.iter().any(|pending| pending.spine == spine && pending.id == id)
        {
            return;
        }
        if self.pending.len() >= MAX_PENDING_ANCHORS {
            for pending in std::mem::take(&mut self.pending) {
                self.bound.push((pending.spine, pending.id, pending.fallback));
            }
        }
        self.pending.push(PendingAnchor { spine, id, word: None, fallback: page });
    }

    /// The word at `pos` is about to join the block: it is what follows every anchor still
    /// waiting for a word.
    fn note_word(&mut self, pos: SourcePos) {
        for pending in &mut self.pending {
            pending.word.get_or_insert(pos);
        }
    }

    /// Binds the anchors waiting for which `takes` holds to `page`.
    fn bind_where(&mut self, page: u32, takes: impl Fn(&PendingAnchor) -> bool) {
        let bound = &mut self.bound;
        self.pending.retain(|pending| {
            let taken = takes(pending);
            if taken {
                bound.push((pending.spine, pending.id, page));
            }
            !taken
        });
    }

    /// Binds the anchors whose first word is in a line of words at these positions on `page`.
    fn bind_line(&mut self, words: &RangeInclusive<SourcePos>, at: BlockPage) {
        if !self.pending.is_empty() {
            let first = self.bound.len();
            self.bind_where(at.page, |pending| pending.word.is_some_and(|word| words.contains(&word)));
            // They go with the line if it goes to the next page.
            self.lines.retain(|(_, line)| line.page >= at.page);
            self.lines.extend((first..self.bound.len()).map(|bound| (bound as u32, at)));
        }
    }

    /// The lines from the element `moved.from` of the page `moved.page` on went to the next page,
    /// and the anchors bound to them with them.
    fn moved(&mut self, moved: Moved) {
        for (bound, line) in &mut self.lines {
            *line = line.moved(moved);
            if let Some(bound) = self.bound.get_mut(*bound as usize) {
                bound.2 = line.page;
            }
        }
    }

    /// A picture is placed on `page`: the anchors waiting without a word take it.
    fn bind_picture(&mut self, page: u32) {
        self.bind_where(page, |pending| pending.word.is_none());
    }

    /// A part ends on `page`: every anchor still waiting takes it.
    fn bind_all(&mut self, page: u32) {
        self.bind_where(page, |_| true);
        self.pending = Vec::new();
        self.lines = Vec::new();
        // Kept for the rest of the book: no room to spare.
        self.bound.shrink_to_fit();
    }

    /// An event of the part `spine` comes while `page` is being filled: the parts before it are
    /// done, and it and every part skipped start there.
    fn reach_part(&mut self, spine: u16, page: u32) {
        while self.part_starts.len() <= usize::from(spine) {
            self.part_starts.push(page);
        }
        self.parts_done = self.parts_done.max(spine);
    }
}

/// Lays out the events of a document into pages, a batch at a time.
///
/// What it does with each event:
/// - `Language`: with hyphenation on in the [`LayoutSettings`], the patterns of that language
///   hyphenate the words laid out from then on: the built-in ones, else those of the pattern file
///   that [`Paginator::with_pattern_files`] finds for the tag, else none.
/// - `Direction`: right-to-left (or back) for the open block and the blocks after it.
/// - `BlockStart`: opens a block; a block still open is closed first. Alignment
///   [`Align::Default`] is the reader's paragraph setting; the first line is indented by the
///   block's [`Block::indent`] in pixels, or by the setting if it has none (not at all when
///   centred). A block with [`Block::break_before`] starts a page unless the page is empty;
///   unlike `PageBreak` it ends no part in the HTML rules.
/// - `Run`: its words join the open block (a paragraph opens for words outside any block). A
///   block that grows past [`MAX_WORDS_PER_BLOCK`] words is laid out as [`LongBlocks`] says.
///   With `glue` ([`crate::Typesetting::joined_runs`]) its first word goes on the last word of
///   the block, with no space and no line break between them.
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
///   first, or of the page that a page break or the end ends ([`Paginator::anchor_page`]). The
///   first anchor of an id counts. When [`MAX_PENDING_ANCHORS`] anchors wait, one more binds
///   them all to the pages on which they came.
/// - `SpaceBelow`: the bottom inset of the open block from now on.
/// - `NoteRef`: marks the last word of the open block as a reference to the note, which the
///   line of that word carries to its page ([`Page::notes`]); nothing without a word. A link
///   open is a reference to a note (a raised mark): its words are in no link.
/// - `LinkStart` … `LinkEnd`: the words between them are in the link, which each line of them
///   carries to its page as the run of its words ([`Page::links`]), in every block they are in.
///   A link without words is none. `Target`: nothing (the reader finds them in the source).
/// - `NoteStart` … `NoteEnd`: a note body, not of the flow: every event between them is left
///   out, as if it were not there. With [`Paginator::with_note_index`] the note and the position
///   of its `NoteStart` are kept for [`Paginator::take_notes`].
///
/// The insets of a block ([`paperust_doc::Insets`]) move its lines: `left` and `right` narrow
/// them, `top` comes before the first line laid out, `bottom` after the last line when the block
/// is laid out to its end; after that the block, if it goes on, has no insets.
///
/// Every word is at the position of its run plus its offset in the run (a marker at the position
/// of its event), and never before the word before it; the pieces of a word split by
/// hyphenation keep its position (a CJK character split out of a word has its own), and a
/// picture is never before the word before it either. A page starts at its first word or
/// picture ([`Page::start`]).
///
/// These are the rules of the parsers this paginator replaced (plain text, Markdown, FB2, HTML),
/// kept so that their pages stay the same; see `docs/DOC_IR.md` of the paperust repository.
pub struct Paginator {
    settings: LayoutSettings,
    hyphenator: Hyphenator,
    /// The direction of the blocks, as the last [`Event::Direction`] left it.
    direction: Direction,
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
    /// The size of the run in percent of its block's, and whether it is in small capitals.
    run_size: u16,
    run_small_caps: bool,
    run_baseline: Baseline,
    /// The first word of the run goes on the last word of the block (a run with `glue` that
    /// starts with a letter).
    run_glue: bool,
    run_pos: SourcePos,
    /// The size step of the open block ([`Face::size`]) and its line height in percent of its
    /// font's.
    block_size: i8,
    line_scale: u16,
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
    /// Finds the pattern files of languages that are not built in.
    pattern_files: Option<Box<PatternFiles>>,
    /// A chapter started ([`Event::ChapterStart`]) and waits to learn its page.
    chapter_start: bool,
    /// The words of runs name the last chapter ([`Event::TitleStart`]).
    naming: bool,
    /// The last `Chapter` was past [`MAX_SECTIONS`]: the title that follows names nothing.
    chapter_dropped: bool,
    /// Pages emitted since the start of the document.
    pages: u32,
    /// The page of the first line of the open block, once it has one.
    block_page: Option<BlockPage>,
    /// The title of the chapter the open block starts, until its first line is placed.
    chapter: Option<String>,
    chapters: Chapters,
    /// Anchors and parts, once an anchor came or with the HTML rules.
    anchors: Option<Box<Anchors>>,
    /// The spine of the last event taken: the part a page break ends.
    part: u16,
    /// With the HTML rules: the part has events and its last page is not emitted yet.
    part_open: bool,
    /// The page a [`Step::Break`] started, while nothing else completed a page: if it is still
    /// empty when the part ends, it is not emitted (a break after the last block of a document).
    broke_at: Option<u32>,
    /// Lines of the open block laid out past the page limit.
    overflow: Overflow,
    /// The note bodies the events are in ([`Event::NoteStart`]): their events are left out.
    note_depth: u32,
    /// The notes found and not taken yet, with the positions of their bodies, once
    /// [`Paginator::with_note_index`] asked for them.
    notes: Option<Vec<(NoteId, SourcePos)>>,
    /// The link open ([`Event::LinkStart`]).
    link: Option<LinkTarget>,
    /// The table being read ([`Event::TableStart`]), until it is laid out.
    table: Option<Box<table::Table>>,
    /// The cell of the last [`Event::CellStart`], until it starts ([`Step::TableCell`]).
    table_cell: Cell,
    /// The run is a marker: one word with its spaces ([`Step::TableWords`]).
    run_marker: bool,
}

impl Paginator {
    pub fn new(settings: LayoutSettings) -> Self {
        Self {
            settings,
            hyphenator: Hyphenator::new(),
            direction: Direction::Auto,
            html: false,
            sheet: Sheet::default(),
            open: None,
            opening: Block::PARAGRAPH,
            block: None,
            run: Vec::new(),
            cursor: 0,
            run_style: Style::Regular,
            run_size: 100,
            run_small_caps: false,
            run_baseline: Baseline::Normal,
            run_glue: false,
            run_pos: SourcePos::START,
            block_size: 0,
            line_scale: 100,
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
            pattern_files: None,
            chapter_start: false,
            naming: false,
            chapter_dropped: false,
            pages: 0,
            block_page: None,
            chapter: None,
            chapters: Chapters::default(),
            anchors: None,
            part: 0,
            part_open: false,
            broke_at: None,
            overflow: Overflow::default(),
            note_depth: 0,
            notes: None,
            link: None,
            table: None,
            table_cell: Cell::DATA,
            run_marker: false,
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

    /// Keeps the notes whose bodies come ([`Event::NoteStart`]) with the positions of their
    /// starts, for an index of the notes of the book ([`Paginator::take_notes`]). A batch ends
    /// once [`MAX_NOTES_PER_BATCH`] wait, with or without a page: the caller takes them between
    /// batches.
    pub fn with_note_index(mut self) -> Self {
        self.notes = Some(Vec::new());
        self
    }

    /// The notes found since the last call ([`Paginator::with_note_index`]), in the order of the
    /// book, each with the position of its body.
    pub fn take_notes(&mut self) -> Vec<(NoteId, SourcePos)> {
        self.notes.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Names the file a page shows for a picture: the `path` of its [`PageElement::Image`].
    /// Without it the path is the handle in 16 hexadecimal digits.
    pub fn with_image_names(mut self, names: impl Fn(ImageHandle) -> String + Send + 'static) -> Self {
        self.image_names = Some(Box::new(names));
        self
    }

    /// Finds the patterns of a language that is not built in: with hyphenation on, an
    /// [`Event::Language`] whose tag names no built-in language asks `find` for a pattern file
    /// with the tag as the event gives it. Without it, or when `find` has none, only explicit
    /// hyphens break the words of that language.
    pub fn with_pattern_files(mut self, find: impl FnMut(&str) -> Option<Arc<PatternFile>> + Send + 'static) -> Self {
        self.pattern_files = Some(Box::new(find));
        self
    }

    /// The chapters so far, with the pages of their first lines counted from the start of the
    /// document.
    pub fn sections(&self) -> &[Section] {
        &self.chapters.sections
    }

    /// The page of the anchor `id` in the file `spine`, once it is known ([`Event::Anchor`]).
    pub fn anchor_page(&self, spine: u16, id: &str) -> Option<u32> {
        self.anchors.as_ref()?.page(spine, id)
    }

    /// The first page of the part `spine` ([`Paginator::with_html_blocks`]), once the paginator
    /// reached it, or a part after it.
    pub fn part_start(&self, spine: u16) -> Option<u32> {
        // The first part starts the book; the record of parts is made when a second one comes.
        if spine == 0 && self.html {
            return Some(0);
        }
        self.anchors.as_ref()?.part_starts.get(usize::from(spine)).copied()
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
            line_compression: self.settings.line_compression,
            viewport_height: i32::from(self.settings.viewport_height),
            typesetting: self.settings.typesetting,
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
                    self.end_table();
                    self.steps.extend([Step::Drain, Step::Finish]);
                }
                Ok(Some(located)) => {
                    soft_breaks += u32::from(matches!(located.event, Event::SoftBreak));
                    self.take(located.event, located.pos, batch.total);
                    if self.notes.as_ref().is_some_and(|notes| notes.len() >= MAX_NOTES_PER_BATCH) {
                        break true;
                    }
                }
            }
        };
        self.pages = batch.total;
        ok
    }

    /// Turns an event into steps, or applies it at once when it places nothing. `page` is the page
    /// being filled: the queue is empty when an event is taken.
    fn take(&mut self, event: Event, pos: SourcePos, page: u32) {
        // Notes place nothing, and the events of their bodies are not there for the flow.
        match event {
            Event::NoteStart(_) if self.note_depth > 0 => self.note_depth += 1,
            Event::NoteEnd => self.note_depth = self.note_depth.saturating_sub(1),
            _ if self.note_depth > 0 => {}
            Event::NoteStart(id) => {
                self.note_depth = 1;
                if let Some(notes) = self.notes.as_mut() {
                    notes.push((NoteId::new(pos.spine, id), pos));
                }
            }
            Event::NoteRef { spine, id } if self.table.as_ref().is_some_and(|table| table.reading()) => {
                self.link = None;
                if let Some(table) = self.table.as_mut() {
                    table.mark_note(NoteId::new(spine, id));
                }
            }
            Event::NoteRef { spine, id } => {
                if let Some(block) = self.block.as_mut().filter(|_| self.open.is_some()) {
                    block.mark_note(NoteId::new(spine, id));
                }
                if self.link.take().is_some()
                    && let Some(block) = self.block.as_mut()
                {
                    block.cancel_link();
                }
            }
            Event::LinkStart(link) => {
                let target = match link {
                    Link::Internal { spine, id: "" } => LinkTarget::Start(spine),
                    Link::Internal { spine, id } => LinkTarget::Internal(NoteId::new(spine, id)),
                    Link::External(url) => LinkTarget::External(url.into()),
                };
                match self.table.as_mut().filter(|table| table.reading()) {
                    Some(table) => table.start_link(target.clone()),
                    None => {
                        if let Some(block) = self.block.as_mut() {
                            block.start_link(target.clone());
                        }
                    }
                }
                self.link = Some(target);
            }
            Event::LinkEnd => {
                if let Some(table) = self.table.as_mut().filter(|table| table.reading()) {
                    table.end_link();
                    self.link = None;
                } else if self.link.take().is_some()
                    && let Some(block) = self.block.as_mut()
                {
                    block.end_link();
                }
            }
            Event::Target(_) => {}
            _ => self.take_flow(event, pos, page),
        }
    }

    /// [`Self::take`] for an event of the flow.
    fn take_flow(&mut self, event: Event, pos: SourcePos, page: u32) {
        if !matches!(event, Event::PageBreak) {
            self.start_waiting_chapter(page);
        }
        self.sheet.last = pos;
        self.part = pos.spine;
        if self.html {
            self.part_open |= !matches!(event, Event::Language(_) | Event::PageBreak);
            if pos.spine > 0 {
                self.anchors.get_or_insert_default().reach_part(pos.spine, page);
            }
        }
        if self.table.is_some() && self.take_in_table(&event, pos) {
            return;
        }
        match event {
            Event::Language(tag) => {
                if self.settings.hyphenation {
                    self.hyphenator = Hyphenator::for_language(tag);
                    if self.hyphenator.language().is_none()
                        && let Some(file) = self.pattern_files.as_mut().and_then(|find| find(tag))
                    {
                        self.hyphenator = Hyphenator::with_patterns(file);
                    }
                }
            }
            Event::Direction(direction) => {
                self.direction = direction;
                if let Some(block) = self.block.as_mut() {
                    block.set_direction(direction);
                }
            }
            Event::BlockStart(block) => {
                self.opening = block;
                let restyle = self.html && self.open.is_some() && self.block.as_ref().is_none_or(ParsedText::is_empty);
                if !restyle {
                    self.end_block();
                }
                if block.break_before {
                    self.steps.push_back(Step::Break);
                }
                self.steps.push_back(if restyle { Step::Restyle } else { Step::Open });
            }
            // With `glue`, the first word goes on the last word of the block
            // (`Typesetting::joined_runs`).
            Event::Run { text, style, glue } => {
                debug_assert!(text.len() <= MAX_RUN_BYTES, "a run of {} bytes", text.len());
                if self.open.is_none() {
                    self.opening = Block::PARAGRAPH;
                    self.steps.push_back(Step::Open);
                }
                self.run.clear();
                self.run.extend_from_slice(text);
                self.cursor = 0;
                self.set_run_style(style);
                self.run_glue = glue && text.first().is_some_and(|byte| *byte != b' ');
                self.run_pos = pos;
                self.steps.push_back(Step::Words);
                // The words name the chapter that waits for its first line, or the last one.
                let title = match self.chapter.as_mut() {
                    Some(waiting) => Some(waiting),
                    None => self.chapters.sections.last_mut().map(|section| &mut section.title),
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
                    match self.block_page {
                        Some(at) => {
                            // A chapter past the cap is not named either.
                            self.chapter_dropped = !self.chapters.add(at, title.to_string());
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
                    None => self.chapters.sections.last().is_some_and(|section| section.title.is_empty()),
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
                self.set_run_style(style);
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
                // Never before the word before it.
                let pos = pos.max(self.last_word);
                self.last_word = pos;
                (self.picture, self.picture_size, self.picture_pos) = (image.handle, (image.width, image.height), pos);
                self.steps.push_back(Step::Picture);
            }
            Event::PageBreak => self.steps.extend([Step::Drain, Step::PageBreak]),
            Event::BlockEnd => self.end_block(),
            Event::Anchor(id) => self.anchors.get_or_insert_default().defer(pos.spine, id, page),
            Event::TableStart => self.start_table(),
            Event::NoteRef { .. }
            | Event::NoteStart(_)
            | Event::NoteEnd
            | Event::LinkStart(_)
            | Event::LinkEnd
            | Event::Target(_)
            | Event::RowStart
            | Event::CellStart(_)
            | Event::CellEnd
            | Event::RowEnd
            | Event::TableEnd => {}
        }
    }

    /// [`Self::take_flow`] for an event while a table is open; false for an event that goes on
    /// as anywhere else.
    fn take_in_table(&mut self, event: &Event, pos: SourcePos) -> bool {
        let Some(table) = self.table.as_mut() else { return false };
        if table.ended {
            return false;
        }
        if table.is_text() {
            // Paragraphs: a cell is a block.
            match event {
                Event::CellStart(_) => {
                    self.end_block();
                    self.opening = Block::PARAGRAPH;
                    self.steps.push_back(Step::Open);
                }
                Event::CellEnd => self.end_block(),
                Event::TableEnd => self.end_table(),
                Event::TableStart | Event::RowStart | Event::RowEnd => {}
                _ => return false,
            }
            return true;
        }
        match *event {
            Event::TableStart => {}
            Event::RowStart => table.start_row(),
            Event::CellStart(cell) => {
                if !table.has_cell_room() {
                    self.steps.push_back(Step::Table);
                }
                self.table_cell = cell;
                self.steps.push_back(Step::TableCell);
            }
            Event::CellEnd => table.end_cell(),
            Event::RowEnd => table.end_row(),
            Event::TableEnd => self.end_table(),
            // A table is in one file of the book: words of another end it.
            Event::Run { .. } | Event::Marker { .. } if !table.holds(pos) => {
                self.end_table();
                return false;
            }
            Event::Run { text, style, glue } => {
                debug_assert!(text.len() <= MAX_RUN_BYTES, "a run of {} bytes", text.len());
                self.run.clear();
                self.run.extend_from_slice(text);
                self.cursor = 0;
                self.set_run_style(style);
                self.run_glue = glue && text.first().is_some_and(|byte| *byte != b' ');
                (self.run_pos, self.run_marker) = (pos, false);
                self.steps.push_back(Step::TableWords);
            }
            Event::Marker { text, style } => {
                debug_assert!(text.len() <= MAX_RUN_BYTES, "a marker of {} bytes", text.len());
                self.run.clear();
                self.run.extend_from_slice(text);
                self.cursor = 0;
                self.set_run_style(style);
                (self.run_pos, self.run_marker, self.run_glue) = (pos, true, false);
                self.steps.push_back(Step::TableWords);
            }
            Event::LineBreak | Event::BlockStart(_) | Event::BlockEnd | Event::EmptyLine => table.add_break(),
            Event::SoftBreak
            | Event::SpaceBelow(_)
            | Event::Chapter(_)
            | Event::ChapterStart
            | Event::TitleStart
            | Event::TitleEnd => {}
            // What a table cannot hold ends it.
            Event::Image(_) | Event::PageBreak => {
                self.end_table();
                return false;
            }
            Event::Language(_) | Event::Direction(_) | Event::Anchor(_) => return false,
            Event::NoteRef { .. }
            | Event::NoteStart(_)
            | Event::NoteEnd
            | Event::LinkStart(_)
            | Event::LinkEnd
            | Event::Target(_) => {}
        }
        true
    }

    /// The steps that lay out the words of the open block so far and go on with it in a fresh
    /// piece, before something that is not a line comes between its lines.
    fn break_block(&mut self) {
        if self.open.is_some() && self.block.as_ref().is_some_and(|block| !block.is_empty()) {
            self.steps.extend([Step::Drain, Step::Continue]);
        }
    }

    /// The page being filled, `page`, is empty and only a [`Step::Break`] started it: the part
    /// ends without it. Taken: a part end forgets the break.
    fn ends_on_break(&mut self, page: u32) -> bool {
        self.broke_at.take() == Some(page) && self.sheet.page.elements.is_empty()
    }

    /// A chapter that [`Event::ChapterStart`] started starts on `page`, unless the last one does.
    fn start_waiting_chapter(&mut self, page: u32) {
        if std::mem::take(&mut self.chapter_start) && self.chapters.sections.last().is_none_or(|last| last.page != page)
        {
            // At what comes next on the page.
            let index = self.sheet.page.elements.len() as u32;
            self.chapters.add(BlockPage { page, index }, String::new());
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

    /// The words of a block that opens, at its size, which [`Self::block_size`] and
    /// [`Self::line_scale`] now hold.
    fn new_block(&mut self, block: Block, measure: &dyn TextMeasure) -> ParsedText {
        self.size_block(block, measure);
        let mut text = ParsedText::new(
            self.block_style(block.align),
            self.settings.indent_level,
            self.settings.hyphenation,
            false,
        )
        .with_typesetting(self.settings.typesetting)
        .with_indent(block.indent)
        .with_size(self.block_size);
        text.set_direction(self.direction);
        if let Some(link) = &self.link {
            text.start_link(link.clone());
        }
        text
    }

    /// The size step of a block and its line height: its own size, or that of a heading of its
    /// level ([`Typesetting::heading_sizes`]), or the body text's.
    fn size_block(&mut self, block: Block, measure: &dyn TextMeasure) {
        self.block_size = match (block.size, block.role) {
            (Some(size), _) => measure.size_step(0, size),
            (None, Role::Heading(level)) if self.settings.typesetting.heading_sizes => {
                measure.size_step(0, heading_size(level))
            }
            _ => 0,
        };
        self.line_scale = block.line_height.map_or(100, line_height_scale);
    }

    /// The style of the words of the run that came.
    fn set_run_style(&mut self, style: InlineStyle) {
        self.run_style = font_style(style);
        (self.run_size, self.run_small_caps, self.run_baseline) = (style.size, style.small_caps, style.baseline);
    }

    /// The face of the words of the run, in the open block.
    fn run_face(&self, measure: &dyn TextMeasure) -> Face {
        let size =
            if self.run_size == 100 { self.block_size } else { measure.size_step(self.block_size, self.run_size) };
        Face { style: self.run_style, size, small_caps: self.run_small_caps, baseline: self.run_baseline }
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
                    self.block = Some(self.new_block(block, measure));
                    self.open = Some(block);
                    (self.block_page, self.chapter) = (None, None);
                    self.mark = MARK;
                }
                Step::Restyle => {
                    let block = self.opening;
                    let style = self.block_style(block.align);
                    self.size_block(block, measure);
                    match self.block.as_mut() {
                        Some(text) => {
                            text.set_style(style);
                            text.set_indent(block.indent);
                            text.set_size(self.block_size);
                        }
                        None => self.block = Some(self.new_block(block, measure)),
                    }
                    self.open = Some(block);
                    (self.block_page, self.chapter) = (None, None);
                }
                Step::Words => {
                    let open = *self.open.get_or_insert(Block::PARAGRAPH);
                    if self.block.is_none() {
                        self.block = Some(self.new_block(open, measure));
                    }
                    let face = self.run_face(measure);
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
                        // The last CJK character split out of it is the last word.
                        let before = block.len();
                        self.last_word = self.last_word.max(block.add_word_in(word, face, pos));
                        if std::mem::take(&mut self.run_glue) && start == 0 {
                            block.join_word(before);
                        }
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
                        self.block = Some(self.new_block(open, measure));
                    }
                    let face = self.run_face(measure);
                    let pos = self.word_pos(0);
                    if let Some(block) = self.block.as_mut() {
                        if let Some(anchors) = self.anchors.as_deref_mut() {
                            anchors.note_word(pos);
                        }
                        let last = block.add_word_in(std::mem::take(&mut self.run), face, pos);
                        self.last_word = self.last_word.max(last);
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
                    let hyphenator = self.hyphenator.clone();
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
                        heading: matches!(self.open, Some(Block { role: Role::Heading(_), .. })),
                        size: self.block_size,
                        line_scale: self.line_scale,
                        first_page: &mut self.block_page,
                        anchors: self.anchors.as_deref_mut(),
                        chapters: &mut self.chapters,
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
                    if let Some(at) = self.block_page
                        && let Some(title) = self.chapter.take()
                        && !self.chapters.add(at, title)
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
                        self.block = Some(self.new_block(open, measure));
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
                    (self.block_page, self.chapter) = (None, None);
                }
                Step::PageBreak => {
                    let broken = self.ends_on_break(batch.total);
                    if self.html {
                        // The end of a part: its last page, even an empty one, but for one that
                        // only a break before a block started.
                        let anchors = self.anchors.get_or_insert_default();
                        anchors.bind_all(if broken { batch.total - 1 } else { batch.total });
                        anchors.parts_done = anchors.parts_done.max(self.part.saturating_add(1));
                        self.part_open = false;
                    }
                    let within_limit = if self.sheet.page.elements.is_empty() && (!self.html || broken) {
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
                Step::Break => {
                    let within_limit = if self.sheet.page.elements.is_empty() {
                        self.sheet.y = 0;
                        true
                    } else {
                        let within_limit = batch.complete_page(&mut self.sheet);
                        self.broke_at = Some(batch.total);
                        within_limit
                    };
                    self.start_waiting_chapter(batch.total);
                    if !within_limit {
                        return Outcome::Full;
                    }
                }
                Step::Table => {
                    if !self.place_table(batch, measure) {
                        self.steps.push_front(Step::Table);
                        return Outcome::Full;
                    }
                }
                Step::TableCell => match self.table.as_mut() {
                    Some(table) if table.reading() => table.start_cell(self.table_cell),
                    Some(table) if table.is_text() => {
                        // The bounds turned the table into paragraphs: the cell is a block.
                        self.end_block();
                        self.opening = Block::PARAGRAPH;
                        self.steps.push_front(Step::Open);
                    }
                    _ => {}
                },
                Step::TableWords => {
                    if !self.table.as_ref().is_some_and(|table| table.reading()) {
                        // The bounds turned the table into paragraphs: the words go to a block.
                        self.steps.push_front(if self.run_marker { Step::Marker } else { Step::Words });
                        continue;
                    }
                    self.block_size = 0;
                    let face = self.run_face(measure);
                    let marker = self.run_marker;
                    while let Some((start, end)) = if marker {
                        (self.cursor == 0).then_some((0, self.run.len()))
                    } else {
                        next_word(&self.run, self.cursor as usize)
                    } {
                        let Some(table) = self.table.as_mut() else { break };
                        if !table.has_room(end - start) {
                            // The rows kept are laid out first.
                            self.steps.push_front(Step::TableWords);
                            self.steps.push_front(Step::Table);
                            break;
                        }
                        let pos = self.word_pos(start);
                        if let Some(anchors) = self.anchors.as_deref_mut() {
                            anchors.note_word(pos);
                        }
                        let joined =
                            std::mem::take(&mut self.run_glue) && start == 0 && self.settings.typesetting.joined_runs;
                        if let Some(table) = self.table.as_mut() {
                            table.add_word(&self.run[start..end], face, joined, pos);
                        }
                        self.cursor = u32::try_from(end).unwrap_or(u32::MAX);
                    }
                }
                Step::Finish => {
                    let broken = self.ends_on_break(batch.total);
                    if let Some(anchors) = self.anchors.as_mut() {
                        anchors.bind_all(if broken { batch.total - 1 } else { batch.total });
                    }
                    // The last part ends with its last page, even an empty one, but for one that
                    // only a break before a block started.
                    if !self.sheet.page.elements.is_empty() || (self.part_open && !broken) {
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
        self.sheet.push(element, self.picture_pos);
        if let Some(anchors) = self.anchors.as_mut() {
            anchors.bind_picture(batch.total);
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
    pub fn with_image_names(mut self, names: impl Fn(ImageHandle) -> String + Send + 'static) -> Self {
        self.paginator = self.paginator.with_image_names(names);
        self
    }

    /// The rules of HTML; see [`Paginator::with_html_blocks`].
    pub fn with_html_blocks(mut self) -> Self {
        self.paginator = self.paginator.with_html_blocks();
        self
    }

    /// Finds the patterns of languages that are not built in; see
    /// [`Paginator::with_pattern_files`].
    pub fn with_pattern_files(mut self, find: impl FnMut(&str) -> Option<Arc<PatternFile>> + Send + 'static) -> Self {
        self.paginator = self.paginator.with_pattern_files(find);
        self
    }

    /// Keeps the notes found for an index of them; see [`Paginator::with_note_index`].
    pub fn with_note_index(mut self) -> Self {
        self.paginator = self.paginator.with_note_index();
        self
    }

    /// The notes found since the last call; see [`Paginator::take_notes`].
    pub fn take_notes(&mut self) -> Vec<(NoteId, SourcePos)> {
        self.paginator.take_notes()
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
