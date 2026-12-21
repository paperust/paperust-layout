//! Tables ([`Event::TableStart`](paperust_doc::Event::TableStart)): the cells of a table are kept
//! until the table ends, or until the kept cells reach a bound, then measured and laid out as rows.
//!
//! - **Columns.** Every cell is measured once: its narrowest width, the widest of its words with
//!   the words glued to them, or with hyphenation on the widest piece of a word between its break
//!   points with its hyphen (a piece wider than a third of the page counted as a third); and its
//!   widest, its paragraphs each on one line. A column takes the most of its cells that span it
//!   alone; a cell that spans columns adds what they lack, shared out evenly. If the widest
//!   widths fit the page the columns take them; if only the narrowest do, each column gets its
//!   narrowest width and a share of the rest by what it lacks of its widest; if the narrowest
//!   widths pass the page by at most three quarters, they are squeezed to it (the line breaking
//!   then splits the words that do not fit); otherwise, or when the columns would be narrower
//!   than a line and a half each, the table is laid out as a **list** (below).
//! - **Rows.** A row is as tall as its tallest cell; it goes to the next page whole, unless it
//!   is taller than a page, when it is cut between lines (each cell's lines that fit stay, the
//!   rest go on at the top of the next page in boxes without their top rule; that page starts
//!   after the last word of this one, so a place among them stays here). A cell spanning rows
//!   has its words in its first row, which grows to hold them, and boxes without a top rule
//!   below it, which take the bottom rule of the boxes they overlap, so that its frame reads as
//!   one. The header rows (the first rows whose cells are all headers, at most three, and only if
//!   they take at most a third of the page) go on a page only with the first row under them (its
//!   first lines if it is taller than a page), and are drawn again at the top of every page the
//!   table goes on to, as repeated lines ([`Page::repeats`](crate::Page::repeats)); no box goes
//!   on a header box. A heading right before a table goes to the next page with its first row
//!   ([`Typesetting::keep_with_next`](crate::Typesetting::keep_with_next)).
//! - **The list.** A table too wide for the page: every cell of every row in a row of its own,
//!   the words of its column's header on its left (in at most two fifths of the width, repeated
//!   lines), a little space between the rows of the table. One header row whose every cell is
//!   over a cell of the first row shows there, as its labels; other header rows go first, in one
//!   box, line under line.
//! - **Bounds.** At most [`MAX_TABLE_WORDS`] words of [`MAX_TABLE_TEXT`] bytes in
//!   [`MAX_TABLE_CELLS`] cells are kept, in at most [`MAX_TABLE_COLUMNS`] columns (cells past the
//!   last column join the last cell of their row), with the marks between them, each 16 bytes,
//!   in buffers reserved once (about 25 KiB), and the targets of the links of their words. When
//!   one more would pass them, the complete rows kept are laid out, their columns or the list
//!   chosen from them, and the rest of the table follows by those columns, row after row; a row
//!   too long for the bounds alone is cut there and its rest goes on in boxes that go on the part
//!   laid out. If not even the first row fits the bounds, the cells kept and the rest of the
//!   table are laid out as paragraphs, one a cell. Words of another file of the book end the
//!   table.
//! - Cells are laid out left aligned (header cells centred) at the body size, a right-to-left
//!   paragraph from the right of its cell; the columns keep their order from the left. The rows
//!   of `tfoot` are laid out where the source has them.
//!
//! The words keep their positions; the lines of a row go to the page cell after cell, so the
//! words of a page are in the order of the source, but for a row cut between pages, whose later
//! lines of an earlier cell follow the first lines of the cells after it, and for the labels of
//! a list shown in its first row.

use std::collections::VecDeque;
use std::ops::Range;

use paperust_doc::{Cell, NoteId, SourcePos};
use paperust_hyphen::Hyphenator;

use super::{Batch, Cut, MAX_KEPT_HEADING_LINES, Paginator, Tail, line_height};
use crate::measure::{TextMeasure, sized};
use crate::page::{BlockStyle, LinkTarget, PageCell, PageElement, PageLink, PageNote, TextLine};
use crate::parsed_text::{Face, LayoutContext, LineInfo, ParsedText, run_width};

/// Most columns of a table; a cell past them joins the last cell of its row.
pub const MAX_TABLE_COLUMNS: usize = 64;
/// Most cells kept before the rows kept are laid out.
pub const MAX_TABLE_CELLS: usize = 256;
/// Most words kept before the rows kept are laid out: the window of the line breaking of one
/// paragraph, so a table takes about the memory of a paragraph.
pub const MAX_TABLE_WORDS: usize = 512;
/// Most bytes of text kept before the rows kept are laid out.
pub const MAX_TABLE_TEXT: usize = 6 * 1024;
/// Most items kept: the words, and the marks of line breaks, links and notes between them. A
/// word takes at most three (with the start and the end of its link), and one is kept free for
/// the end of the link open.
const MAX_TABLE_ITEMS: usize = 768;
/// Most bytes of the addresses of the links out of the book kept.
const MAX_TABLE_URL_BYTES: usize = 4 * 1024;
/// Most header rows drawn again on the pages a table goes on to.
const MAX_HEADER_ROWS: u32 = 3;
/// The rules between cells, and the space between a rule and the text, in pixels.
const RULE: i32 = 1;
const PAD_X: i32 = 4;
const PAD_Y: i32 = 2;
/// The labels of a list take at most this share of its width, in percent.
const LABEL_SHARE: i32 = 40;

/// The bytes of the address of a link out of the book.
fn url_len(target: &LinkTarget) -> usize {
    match target {
        LinkTarget::External(url) => url.len(),
        _ => 0,
    }
}

/// What a table keeps of its cells, in order; 16 bytes.
#[derive(Debug, Clone, Copy)]
enum Item {
    /// A word: `Table::text[at..at + len]` (a marker with its spaces), in its face, joined to
    /// the word before it or not, at the offset `byte` of the file `Table::spine`.
    Word {
        at: u32,
        byte: u32,
        len: u16,
        face: Face,
        joined: bool,
    },
    /// The words after it start a new line of the cell.
    Break,
    /// The words after it are in the link `Table::links[index]`, up to a `LinkEnd`.
    LinkStart(u16),
    LinkEnd,
    /// The word before it refers to the note `Table::notes[index]`.
    Note(u16),
}

const _: () = assert!(size_of::<Item>() <= 16);

/// The link open in a table: its target, until its first word comes, then its index in
/// `Table::links`.
#[derive(Debug, Clone)]
enum OpenLink {
    Waiting(LinkTarget),
    Kept(u16),
}

/// A cell of a table: its items `first..end`, its row (counted from the first of the table), its
/// first column, the columns and rows it spans, and whether it is a header. `continued`: it goes
/// on a cell laid out before, whose row the bounds cut.
#[derive(Debug, Clone, Copy)]
struct TableCell {
    first: u32,
    end: u32,
    row: u32,
    column: u16,
    colspan: u16,
    rowspan: u16,
    header: bool,
    continued: bool,
}

const _: () = assert!(size_of::<TableCell>() <= 20);

/// How a table is laid out.
#[derive(Debug, Clone, PartialEq)]
enum Mode {
    /// Not chosen yet: the first rows are being read.
    Open,
    /// Rows of cells; the left edge of the box of each column, then the right edge of the table.
    Grid(Vec<i32>),
    /// A list: the width of the labels (0 without a header row).
    List(i32),
    /// Paragraphs, one a cell, laid out by the blocks of the paginator.
    Text,
}

/// A line of a cell: where it is below the top of the cell's text, and how tall it is.
#[derive(Clone)]
struct CellLine {
    line: TextLine,
    info: Option<LineInfo>,
    dy: i32,
    height: i32,
}

/// A cell of a row as it goes on the page: its box, whether its top rule is drawn and whether
/// its lines repeat words shown before.
#[derive(Clone)]
struct Piece {
    x: i32,
    width: i32,
    open_top: bool,
    repeat: bool,
    lines: Vec<CellLine>,
}

impl Piece {
    fn height(&self) -> i32 {
        self.lines.last().map_or(0, |line| line.dy + line.height)
    }
}

/// A row as it goes on the page: its cells, framed or not (paragraphs), and the space after it.
#[derive(Clone)]
struct Row {
    pieces: Vec<Piece>,
    boxed: bool,
    gap: i32,
    /// The rows of the table it holds are header rows.
    header: bool,
}

/// A table being read and laid out.
pub(super) struct Table {
    items: Vec<Item>,
    text: Vec<u8>,
    cells: Vec<TableCell>,
    /// The targets of the links and the notes of the items: one for each link with a word.
    links: Vec<LinkTarget>,
    notes: Vec<NoteId>,
    /// The bytes of the addresses of `links`.
    url_bytes: usize,
    /// The file of the book the words are in (a table is in one).
    spine: Option<u16>,
    words: usize,
    /// The rows started, the row of the last cell, and whether a row and a cell are open.
    rows: u32,
    row_open: bool,
    cell_open: bool,
    /// The cell open has a word since its start or its last break.
    cell_words: bool,
    /// The link open, and whether the cell open has its start.
    link: Option<OpenLink>,
    link_in_cell: bool,
    /// The next free column of the row open, the columns so far, and for each column the row
    /// up to which (exclusive) a cell spanning rows covers it.
    next_column: u16,
    columns: u16,
    covered: Vec<u32>,
    /// The cells of complete rows: `cells[..complete]`.
    complete: usize,
    /// The table ended (or something that cannot be in a table came): what is kept is the last.
    pub(super) ended: bool,
    mode: Mode,
    /// The rows before this one are header rows.
    header_rows: u32,
    /// The header rows as they go on a page, to draw again ([`Mode::Grid`]).
    header: Vec<Row>,
    /// The labels of a list: per column, the lines of its header ([`Mode::List`]).
    labels: Vec<Option<Vec<CellLine>>>,
    /// The header row shown as the labels of the first row under it: per header cell, its
    /// column and items ([`Mode::List`]).
    inline_labels: Vec<(u16, u32, u32)>,
    /// The next cell to lay out, and the row being put on the pages (cut by a page end).
    cursor: usize,
    /// The rows to put on the pages: one, or the header rows with the first row under them.
    pending: VecDeque<Row>,
    /// The cells of the page `.0` (`Page::cells`) of the last row put that is no header row: an
    /// open box of the next row goes on them.
    above: Option<(u32, Range<usize>)>,
    /// For each column, the row up to which (exclusive) a cell laid out spans it.
    spans: Vec<u32>,
    /// The page on which the last framed row ends, at `sheet.y`: the next row shares its rule.
    framed_on: Option<u32>,
    /// No row of the table is on a page yet.
    first: bool,
    /// The row that the bounds cut: the rest of it goes on in boxes without a top rule.
    cut_row: Option<u32>,
}

impl Table {
    /// A table of `mode`: [`Mode::Open`] to lay it out, [`Mode::Text`] for paragraphs.
    fn new(mode: Mode) -> Self {
        // A table laid out keeps at most its bounds: reserved once, so the buffers never grow
        // past them by doubling.
        let laid_out = mode != Mode::Text;
        let reserve = |count: usize| if laid_out { count } else { 0 };
        Self {
            items: Vec::with_capacity(reserve(MAX_TABLE_ITEMS)),
            text: Vec::with_capacity(reserve(MAX_TABLE_TEXT)),
            cells: Vec::with_capacity(reserve(MAX_TABLE_CELLS)),
            links: Vec::new(),
            notes: Vec::new(),
            url_bytes: 0,
            spine: None,
            words: 0,
            rows: 0,
            row_open: false,
            cell_open: false,
            cell_words: false,
            link: None,
            link_in_cell: false,
            next_column: 0,
            columns: 0,
            covered: Vec::new(),
            complete: 0,
            ended: false,
            mode,
            header_rows: 0,
            header: Vec::new(),
            labels: Vec::new(),
            inline_labels: Vec::new(),
            cursor: 0,
            pending: VecDeque::new(),
            above: None,
            spans: Vec::new(),
            framed_on: None,
            first: true,
            cut_row: None,
        }
    }

    /// A table laid out as rows of cells.
    pub(super) fn laid_out() -> Self {
        Self::new(Mode::Open)
    }

    /// A table whose cells are paragraphs ([`crate::Typesetting::tables`] off).
    pub(super) fn paragraphs() -> Self {
        Self::new(Mode::Text)
    }

    /// The cells go to the blocks of the paginator, as paragraphs.
    pub(super) fn is_text(&self) -> bool {
        self.mode == Mode::Text
    }

    /// The table takes the events of its cells: it is read, not ended, and not paragraphs.
    pub(super) fn reading(&self) -> bool {
        !self.ended && !self.is_text()
    }

    /// The most columns a cell may start in.
    fn column_limit(&self) -> u16 {
        match &self.mode {
            Mode::Grid(edges) => (edges.len() - 1) as u16,
            _ => MAX_TABLE_COLUMNS as u16,
        }
    }

    pub(super) fn start_row(&mut self) {
        if self.row_open {
            self.end_row();
        }
        self.rows = self.rows.saturating_add(1);
        (self.row_open, self.next_column) = (true, 0);
    }

    /// The row of the cells being read.
    fn row(&self) -> u32 {
        self.rows.saturating_sub(1)
    }

    pub(super) fn start_cell(&mut self, cell: Cell) {
        if !self.row_open {
            self.start_row();
        }
        self.end_cell();
        let row = self.row();
        let limit = self.column_limit();
        let mut column = self.next_column;
        while self.covered.get(usize::from(column)).is_some_and(|until| *until > row) {
            column += 1;
        }
        if column >= limit {
            // Past the last column: the cell joins the last cell of its row, on a new line.
            if self.cells.last().is_some_and(|last| last.row == row && last.end as usize == self.items.len()) {
                self.cell_open = true;
                self.add_break();
                return;
            }
            column = limit - 1;
        }
        let colspan = cell.colspan.clamp(1, limit - column);
        let rowspan = cell.rowspan.max(1);
        let at = self.items.len() as u32;
        self.cells.push(TableCell {
            first: at,
            end: at,
            row,
            column,
            colspan,
            rowspan,
            header: cell.header,
            continued: false,
        });
        let end = usize::from(column + colspan);
        if self.covered.len() < end {
            self.covered.resize(end, 0);
        }
        for until in &mut self.covered[usize::from(column)..end] {
            *until = row.saturating_add(u32::from(rowspan));
        }
        self.next_column = column + colspan;
        self.columns = self.columns.max(self.next_column);
        (self.cell_open, self.cell_words) = (true, false);
    }

    pub(super) fn end_cell(&mut self) {
        if !self.cell_open {
            return;
        }
        if matches!(self.items.last(), Some(Item::Break)) {
            self.items.pop();
        }
        self.close_link_item();
        self.cell_open = false;
        if let Some(cell) = self.cells.last_mut() {
            cell.end = self.items.len() as u32;
        }
    }

    pub(super) fn end_row(&mut self) {
        self.end_cell();
        if self.row_open {
            self.row_open = false;
            self.complete = self.cells.len();
        }
    }

    /// Whether a word of `len` bytes fits the bounds, with the start of its link and the end
    /// of it (the target of a link is kept with its first word, so there are no more links
    /// than words).
    pub(super) fn has_room(&self, len: usize) -> bool {
        let url = match &self.link {
            Some(OpenLink::Waiting(target)) if !self.link_in_cell => url_len(target),
            _ => 0,
        };
        self.words < MAX_TABLE_WORDS
            && self.text.len() + len <= MAX_TABLE_TEXT
            && self.items.len() + 3 <= MAX_TABLE_ITEMS
            && self.url_bytes + url <= MAX_TABLE_URL_BYTES
    }

    /// Whether a word at `pos` is in the file of the words kept.
    pub(super) fn holds(&self, pos: SourcePos) -> bool {
        self.spine.is_none_or(|spine| spine == pos.spine)
    }

    /// Whether one cell more fits the bounds.
    pub(super) fn has_cell_room(&self) -> bool {
        self.cells.len() < MAX_TABLE_CELLS
    }

    /// Adds a word, a marker with its spaces, to the cell open (one opens for words outside a
    /// cell).
    pub(super) fn add_word(&mut self, word: &[u8], face: Face, joined: bool, pos: SourcePos) {
        if !self.cell_open {
            self.start_cell(Cell::DATA);
        }
        self.spine = Some(pos.spine);
        if self.link.is_some() && !self.link_in_cell {
            // The link open starts in this cell with this word; its target is kept with its
            // first word.
            let index = match self.link.take() {
                Some(OpenLink::Kept(index)) => index,
                Some(OpenLink::Waiting(target)) => {
                    self.url_bytes += url_len(&target);
                    self.links.push(target);
                    (self.links.len() - 1) as u16
                }
                None => 0,
            };
            self.link = Some(OpenLink::Kept(index));
            self.items.push(Item::LinkStart(index));
            self.link_in_cell = true;
        }
        let at = self.text.len() as u32;
        self.text.extend_from_slice(word);
        let len = word.len().min(usize::from(u16::MAX)) as u16;
        let joined = joined && self.cell_words;
        self.items.push(Item::Word { at, byte: pos.byte, len, face, joined });
        (self.words, self.cell_words) = (self.words + 1, true);
    }

    /// The words that follow start a new line of the cell open; nothing before its first word.
    pub(super) fn add_break(&mut self) {
        if self.cell_open && self.cell_words && self.items.len() + 2 <= MAX_TABLE_ITEMS {
            self.items.push(Item::Break);
            self.cell_words = false;
        }
    }

    /// The last word refers to a note; the link open is that reference, no link.
    pub(super) fn mark_note(&mut self, note: NoteId) {
        if self.cell_open
            && self.items.len() + 2 <= MAX_TABLE_ITEMS
            && matches!(self.items.last(), Some(Item::Word { .. }))
            && self.notes.len() < usize::from(u16::MAX)
        {
            self.notes.push(note);
            self.items.push(Item::Note((self.notes.len() - 1) as u16));
        }
        let link = self.link.take();
        if std::mem::take(&mut self.link_in_cell)
            && let Some(OpenLink::Kept(index)) = link
        {
            // The words of the link in this cell are in no link, and a target no item names
            // goes.
            let cell_start = self.cells.last().map_or(0, |cell| cell.first as usize);
            let starts = |item: &Item| matches!(item, Item::LinkStart(at) if *at == index);
            if let Some(found) = self.items[cell_start..].iter().rposition(starts) {
                self.items.remove(cell_start + found);
            }
            if usize::from(index) + 1 == self.links.len()
                && !self.items.iter().any(starts)
                && let Some(target) = self.links.pop()
            {
                self.url_bytes -= url_len(&target);
            }
        }
    }

    pub(super) fn start_link(&mut self, target: LinkTarget) {
        self.end_link();
        self.link = Some(OpenLink::Waiting(target));
    }

    pub(super) fn end_link(&mut self) {
        self.close_link_item();
        self.link = None;
    }

    /// Ends the link of the cell open, if it started in the cell.
    fn close_link_item(&mut self) {
        if std::mem::take(&mut self.link_in_cell) {
            self.items.push(Item::LinkEnd);
        }
    }

    /// The text of a word.
    fn word(&self, at: u32, len: u16) -> &[u8] {
        let at = at as usize;
        self.text.get(at..at + usize::from(len)).unwrap_or_default()
    }

    /// The narrowest and widest widths of the text of the items `first..end`: its widest word,
    /// or with `hyphenator` the widest piece of a word between its break points with its
    /// hyphen (as wide as `cap` at most), and its widest paragraph on one line.
    fn widths(
        &self,
        first: u32,
        end: u32,
        measure: &dyn TextMeasure,
        cap: i32,
        hyphenator: Option<&Hyphenator>,
    ) -> (i32, i32) {
        let space = sized(measure, 0).space_width();
        let (mut narrowest, mut widest) = (0, 0);
        let (mut line, mut chain) = (0, 0);
        let mut shown = [0u8; 256];
        for item in &self.items[first as usize..end as usize] {
            match *item {
                Item::Word { at, len, face, joined, .. } => {
                    // Soft hyphens are not drawn.
                    let mut length = 0;
                    let word = self.word(at, len);
                    let mut index = 0;
                    while index < word.len() && length < shown.len() {
                        if word[index..].starts_with(b"\xC2\xAD") {
                            index += 2;
                            continue;
                        }
                        shown[length] = word[index];
                        (length, index) = (length + 1, index + 1);
                    }
                    let width = run_width(measure, &shown[..length], face, None);
                    let before = if joined { chain } else { 0 };
                    chain = before + width;
                    if chain > narrowest
                        && let Some(hyphenator) = hyphenator
                    {
                        // The pieces a line may end in: the first after the words glued before it,
                        // the last before those glued after it.
                        let breaks = hyphenator.break_offsets(&shown[..length], false);
                        if !breaks.is_empty() {
                            let mut piece = [0u8; 260];
                            let mut start = 0;
                            let mut widest_piece = 0;
                            for (index, info) in breaks.iter().enumerate() {
                                let part = &shown[start..info.byte_offset];
                                piece[..part.len()].copy_from_slice(part);
                                let hyphen = usize::from(info.inserts_hyphen);
                                piece[part.len()] = b'-';
                                let mut piece_width = run_width(measure, &piece[..part.len() + hyphen], face, None);
                                if index == 0 {
                                    piece_width += before;
                                }
                                widest_piece = widest_piece.max(piece_width);
                                start = info.byte_offset;
                            }
                            chain = run_width(measure, &shown[start..length], face, None);
                            narrowest = narrowest.max(widest_piece.min(cap));
                        }
                    }
                    narrowest = narrowest.max(chain.min(cap));
                    line += if joined || line == 0 { width } else { space + width };
                }
                Item::Break => {
                    widest = widest.max(line);
                    (line, chain) = (0, 0);
                }
                Item::LinkStart(_) | Item::LinkEnd | Item::Note(_) => {}
            }
        }
        (narrowest, widest.max(line))
    }
}

/// What the lines of a cell are laid out with.
struct CellLayout<'a, 'b> {
    measure: &'a dyn TextMeasure,
    paginator: &'a Paginator,
    batch: &'a Batch<'b>,
}

impl Table {
    /// The lines of the items of `ranges`, one after the other as paragraphs of one cell, at
    /// `width`, centred or not; with their marks (`marks`) or without (repeated words).
    fn lines(
        &self,
        ranges: &[(u32, u32)],
        width: i32,
        centred: bool,
        marks: bool,
        with: &CellLayout<'_, '_>,
    ) -> Vec<CellLine> {
        let settings = &with.paginator.settings;
        let style = if centred { BlockStyle::Center } else { BlockStyle::Left };
        let context = LayoutContext {
            measure: with.measure,
            hyphenator: &with.paginator.hyphenator,
            viewport_width: width.clamp(1, i32::from(u16::MAX)) as u16,
        };
        let fresh = |link: Option<u16>| {
            let mut text = ParsedText::new(style, 0, settings.hyphenation, false)
                .with_typesetting(settings.typesetting)
                .with_indent(Some(0))
                .in_cell();
            text.set_direction(with.paginator.direction);
            if let Some(target) = link.filter(|_| marks).and_then(|link| self.links.get(usize::from(link))) {
                text.start_link(target.clone());
            }
            text
        };
        let mut out = Vec::new();
        let mut dy = 0;
        let mut flush = |text: &mut ParsedText, out: &mut Vec<CellLine>| {
            text.layout_and_extract_lines(
                &context,
                &mut |line, info| {
                    let height = line_height(&line, with.measure, with.batch, 0, 100);
                    let info = marks.then_some(info);
                    out.push(CellLine { line, info, dy, height });
                    dy += height;
                },
                true,
                &mut || false,
            );
        };
        let mut link = None;
        for &(first, end) in ranges {
            let mut text = fresh(link);
            for item in &self.items[first as usize..end as usize] {
                match *item {
                    Item::Word { at, byte, len, face, joined } => {
                        let before = text.len();
                        let pos = SourcePos::new(self.spine.unwrap_or(0), byte);
                        text.add_word_in(self.word(at, len).to_vec(), face, pos);
                        if joined {
                            text.join_word(before);
                        }
                    }
                    Item::Break => {
                        flush(&mut text, &mut out);
                        text = fresh(link);
                    }
                    Item::LinkStart(index) => {
                        link = Some(index);
                        if let Some(target) = self.links.get(usize::from(index)).filter(|_| marks) {
                            text.start_link(target.clone());
                        }
                    }
                    Item::LinkEnd => {
                        link = None;
                        text.end_link();
                    }
                    Item::Note(index) => {
                        if let Some(note) = self.notes.get(usize::from(index)).filter(|_| marks) {
                            text.mark_note(*note);
                        }
                    }
                }
            }
            flush(&mut text, &mut out);
            link = None;
        }
        out
    }
}

impl Paginator {
    /// A table starts ([`paperust_doc::Event::TableStart`]); one open goes on.
    pub(super) fn start_table(&mut self) {
        if self.table.is_some() {
            return;
        }
        self.end_block();
        self.table =
            Some(Box::new(if self.settings.typesetting.tables { Table::laid_out() } else { Table::paragraphs() }));
    }

    /// The table ends: what it kept is laid out ([`Step::Table`](super::Step::Table)), or the
    /// paragraph of its last cell ends.
    pub(super) fn end_table(&mut self) {
        let Some(table) = self.table.as_mut() else { return };
        if table.is_text() {
            self.table = None;
            self.end_block();
        } else if !table.ended {
            table.end_row();
            table.ended = true;
            self.steps.push_back(super::Step::Table);
        }
    }

    /// Lays out what the table kept ([`Step::Table`](super::Step::Table)): every row once it
    /// ended, else its complete rows. Returns false when the page limit stopped it; the next
    /// batch goes on.
    pub(super) fn place_table(&mut self, batch: &mut Batch, measure: &dyn TextMeasure) -> bool {
        let Some(mut table) = self.table.take() else { return true };
        let placed = self.place_kept(&mut table, batch, measure);
        if !placed {
            self.table = Some(table);
            return false;
        }
        if table.ended {
            // The space below the table, as below a paragraph, and a little more under its rule
            // (the paragraphs of a table have theirs).
            if !table.is_text() {
                self.sheet.y += self.settings.paragraph_spacing(batch.line_height) + 2 * PAD_Y;
            }
            return true;
        }
        if table.is_text() {
            // The rest of the table is paragraphs: the words of the cell open go on in a block.
            table.items = Vec::new();
            table.text = Vec::new();
            table.cells = Vec::new();
            table.links = Vec::new();
            table.notes = Vec::new();
            table.url_bytes = 0;
            table.words = 0;
            self.table = Some(table);
            return true;
        }
        table.keep_open_row();
        self.table = Some(table);
        true
    }

    /// The rows of the table kept, onto the pages.
    fn place_kept(&mut self, table: &mut Table, batch: &mut Batch, measure: &dyn TextMeasure) -> bool {
        // The cell open holds the items read so far.
        if table.cell_open
            && let Some(cell) = table.cells.last_mut()
        {
            cell.end = table.items.len() as u32;
        }
        if table.mode == Mode::Open {
            if table.complete > 0 || table.ended {
                self.choose_layout(table, batch, measure);
            } else {
                // Not even the first row fits the bounds: paragraphs.
                table.mode = Mode::Text;
            }
        }
        let end = if table.ended || table.mode == Mode::Text || table.complete == 0 {
            table.cells.len()
        } else {
            table.complete
        };
        loop {
            if table.pending.is_empty() {
                if table.cursor >= end {
                    return true;
                }
                let Some(row) = self.next_row(table, end, batch, measure) else { continue };
                let header = row.header;
                table.pending.push_back(row);
                if header {
                    // The header rows go with the first row under them: all of it, or its first
                    // lines when it is taller than a page.
                    while table.pending.back().is_some_and(|row| row.header) && table.cursor < end {
                        if let Some(row) = self.next_row(table, end, batch, measure) {
                            table.pending.push_back(row);
                        }
                    }
                    if !self.make_room_for_header(table, batch) {
                        return false;
                    }
                }
            }
            if !self.place_row(table, batch) {
                return false;
            }
        }
    }

    /// Chooses the columns or the list from the cells kept, and the header rows.
    fn choose_layout(&mut self, table: &mut Table, batch: &Batch, measure: &dyn TextMeasure) {
        let width = i32::from(self.settings.viewport_width);
        let end = if table.complete > 0 { table.complete } else { table.cells.len() };
        let cells = &table.cells[..end];
        // The header rows: the first rows whose cells are all headers, not all the rows.
        let rows = cells.last().map_or(0, |cell| cell.row + 1);
        let mut header_rows = 0;
        while header_rows < rows.min(MAX_HEADER_ROWS) {
            let mut row = cells.iter().filter(|cell| cell.row == header_rows).peekable();
            if row.peek().is_none() || !row.all(|cell| cell.header) {
                break;
            }
            header_rows += 1;
        }
        if header_rows == rows && (table.ended || table.complete == table.cells.len()) {
            header_rows = 0;
        }
        table.header_rows = header_rows;
        let columns = usize::from(table.columns.max(1));
        let available = width - (columns as i32 + 1) * RULE - 2 * PAD_X * columns as i32;
        let least = batch.line_height * 3 / 2;
        let cap = width / 3;
        let hyphenator = self.settings.hyphenation.then_some(&self.hyphenator);
        let (mut narrowest, mut widest) = (vec![0i32; columns], vec![0i32; columns]);
        let mut spanning = Vec::new();
        for cell in cells {
            let (low, high) = table.widths(cell.first, cell.end, measure, cap, hyphenator);
            let (column, span) = (usize::from(cell.column), usize::from(cell.colspan));
            if span == 1 {
                narrowest[column] = narrowest[column].max(low);
                widest[column] = widest[column].max(high);
            } else {
                spanning.push((column, span, low, high));
            }
        }
        // A cell spanning columns adds what they lack, shared out evenly.
        for (column, span, low, high) in spanning {
            let end = (column + span).min(columns);
            let inner = (end - column - 1) as i32 * (2 * PAD_X + RULE);
            for (sizes, need) in [(&mut narrowest, low), (&mut widest, high)] {
                let have: i32 = sizes[column..end].iter().sum::<i32>() + inner;
                if need > have {
                    let parts = (end - column) as i32;
                    let share = (need - have + parts - 1) / parts;
                    sizes[column..end].iter_mut().for_each(|size| *size += share);
                }
            }
        }
        for (low, high) in narrowest.iter_mut().zip(&mut widest) {
            *low = (*low).max(1);
            *high = (*high).max(*low);
        }
        let (low, high): (i32, i32) = (narrowest.iter().sum(), widest.iter().sum());
        let widths = if available < least * columns as i32 {
            None
        } else if high <= available {
            Some(widest)
        } else if low <= available {
            // Each column its narrowest, and the rest by what it lacks of its widest.
            let (rest, lack) = (i64::from(available - low), i64::from(high - low));
            Some(
                narrowest
                    .iter()
                    .zip(&widest)
                    .map(|(low, high)| low + (i64::from(high - low) * rest / lack) as i32)
                    .collect(),
            )
        } else if low * 4 <= available * 7 {
            Some(
                narrowest
                    .iter()
                    .map(|narrow| (i64::from(*narrow) * i64::from(available) / i64::from(low.max(1))) as i32)
                    .collect(),
            )
        } else {
            None
        };
        table.mode = match widths {
            Some(widths) => {
                let mut edges = Vec::with_capacity(columns + 1);
                let mut x = 0;
                for width in widths {
                    edges.push(x);
                    x += RULE + 2 * PAD_X + width.max(1);
                }
                edges.push(x);
                Mode::Grid(edges)
            }
            None => {
                // The labels: the words of the last header row, in at most two fifths.
                let inner = width - 3 * RULE - 4 * PAD_X;
                let label = if header_rows == 0 {
                    0
                } else {
                    let labels = cells.iter().filter(|cell| cell.row + 1 == header_rows);
                    let widest = labels.map(|cell| table.widths(cell.first, cell.end, measure, cap, None).1).max();
                    widest.unwrap_or(0).clamp(1, inner * LABEL_SHARE / 100)
                };
                Mode::List(label)
            }
        };
        if let Mode::List(label) = table.mode
            && label > 0
        {
            let with = CellLayout { measure, paginator: self, batch };
            let mut labels = vec![None; usize::from(table.columns)];
            for cell in cells.iter().filter(|cell| cell.row + 1 == header_rows) {
                let lines = table.lines(&[(cell.first, cell.end)], label, false, false, &with);
                let column = usize::from(cell.column);
                labels[column..usize::from(cell.column + cell.colspan)].fill(Some(lines));
            }
            table.labels = labels;
            // One header row whose every cell labels a cell of the first row under it: its words
            // show there, as labels, and the box of the header rows goes.
            let header: Vec<&TableCell> = cells.iter().filter(|cell| cell.row == 0).collect();
            let below = |column: u16| cells.iter().any(|cell| cell.row == 1 && cell.column == column);
            if header_rows == 1 && header.iter().all(|cell| cell.colspan == 1 && below(cell.column)) {
                table.inline_labels = header.iter().map(|cell| (cell.column, cell.first, cell.end)).collect();
            }
        }
    }

    /// The next row to put on the pages, from the cell `table.cursor` on, of the cells before
    /// `end`.
    fn next_row(&self, table: &mut Table, end: usize, batch: &Batch, measure: &dyn TextMeasure) -> Option<Row> {
        let with = CellLayout { measure, paginator: self, batch };
        let width = i32::from(self.settings.viewport_width);
        let start = table.cursor;
        let first = table.cells[start];
        match &table.mode {
            Mode::Grid(edges) => {
                let edges = edges.clone();
                let mut stop = start;
                while stop < end && table.cells[stop].row == first.row {
                    stop += 1;
                }
                table.cursor = stop;
                let columns = edges.len() - 1;
                if table.spans.len() < columns {
                    table.spans.resize(columns, 0);
                }
                let cut_row =
                    table.cut_row == Some(first.row) || table.cells[start..stop].iter().any(|cell| cell.continued);
                let mut pieces = Vec::new();
                let mut column = 0;
                let mut cells = table.cells[start..stop].iter().copied().peekable();
                while column < columns {
                    let x = edges[column];
                    match cells.next_if(|cell| usize::from(cell.column) <= column) {
                        Some(cell) => {
                            let span_end = (usize::from(cell.column) + usize::from(cell.colspan)).min(columns);
                            let right = edges[span_end];
                            let inner = right - x - RULE - 2 * PAD_X;
                            let lines = table.lines(&[(cell.first, cell.end)], inner, cell.header, true, &with);
                            for spans in &mut table.spans[usize::from(cell.column)..span_end] {
                                *spans = cell.row.saturating_add(u32::from(cell.rowspan));
                            }
                            // The rest of a row the bounds cut goes on the part above it.
                            pieces.push(Piece { x, width: right - x + RULE, open_top: cut_row, repeat: false, lines });
                            column = span_end.max(column + 1);
                        }
                        None => {
                            // An empty place: under a cell spanning rows or in a row cut by the
                            // bounds, a box that goes on the one above.
                            let open_top = cut_row || table.spans[column] > first.row;
                            let right = edges[column + 1];
                            pieces.push(Piece {
                                x,
                                width: right - x + RULE,
                                open_top,
                                repeat: false,
                                lines: Vec::new(),
                            });
                            column += 1;
                        }
                    }
                }
                let header = first.row < table.header_rows;
                let row = Row { pieces, boxed: true, gap: 0, header };
                if header {
                    table.keep_header(&row, self.settings.viewport_height);
                }
                Some(row)
            }
            Mode::List(label) => {
                let label = *label;
                if first.row < table.header_rows {
                    // The header rows: one box of their cells, line under line.
                    let mut stop = start;
                    while stop < end && table.cells[stop].row < table.header_rows {
                        stop += 1;
                    }
                    table.cursor = stop;
                    if !table.inline_labels.is_empty() {
                        return None;
                    }
                    let ranges: Vec<(u32, u32)> =
                        table.cells[start..stop].iter().map(|cell| (cell.first, cell.end)).collect();
                    let inner = width - 2 * RULE - 2 * PAD_X;
                    let lines = table.lines(&ranges, inner, false, true, &with);
                    let piece = Piece { x: 0, width, open_top: false, repeat: false, lines };
                    return Some(Row { pieces: vec![piece], boxed: true, gap: batch.line_height / 3, header: true });
                }
                table.cursor = start + 1;
                // The space after the last cell of a row of the table.
                let row_ends = match table.cells.get(start + 1) {
                    Some(next) => next.row != first.row,
                    None => table.ended || table.complete == table.cells.len(),
                };
                let gap = if row_ends { batch.line_height / 3 } else { 0 };
                let label_lines = table.labels.get(usize::from(first.column)).cloned().flatten();
                if label == 0 {
                    let inner = width - 2 * RULE - 2 * PAD_X;
                    let lines = table.lines(&[(first.first, first.end)], inner, false, true, &with);
                    let piece = Piece { x: 0, width, open_top: first.continued, repeat: false, lines };
                    return Some(Row { pieces: vec![piece], boxed: true, gap, header: false });
                }
                let label_box = label + 2 * PAD_X + RULE;
                let inner = width - label_box - 2 * RULE - 2 * PAD_X;
                let lines = table.lines(&[(first.first, first.end)], inner, false, true, &with);
                // The first row under a header row shown as labels: its words, there once.
                let shown = (first.row == table.header_rows && !first.continued)
                    .then(|| table.inline_labels.iter().find(|(column, ..)| *column == first.column))
                    .flatten()
                    .map(|&(_, start, stop)| table.lines(&[(start, stop)], label, false, true, &with));
                let repeat = shown.is_none();
                let label_lines = match shown {
                    Some(lines) => lines,
                    None if first.continued => Vec::new(),
                    None => label_lines.unwrap_or_default(),
                };
                let pieces = vec![
                    Piece { x: 0, width: label_box + RULE, open_top: first.continued, repeat, lines: label_lines },
                    Piece { x: label_box, width: width - label_box, open_top: first.continued, repeat: false, lines },
                ];
                Some(Row { pieces, boxed: true, gap, header: false })
            }
            Mode::Text | Mode::Open => {
                table.cursor = start + 1;
                let lines = table.lines(&[(first.first, first.end)], width, false, true, &with);
                let gap = self.settings.paragraph_spacing(batch.line_height);
                Some(Row {
                    pieces: vec![Piece { x: 0, width, open_top: false, repeat: false, lines }],
                    boxed: false,
                    gap,
                    header: false,
                })
            }
        }
    }

    /// Starts a page for the header rows pending and the row under them if they do not fit the
    /// rest of this one; false when the page limit stopped it.
    fn make_room_for_header(&mut self, table: &mut Table, batch: &mut Batch) -> bool {
        let frame = 2 * (RULE + PAD_Y);
        let mut need = 0;
        for row in &table.pending {
            let content = if row.header {
                row.pieces.iter().map(Piece::height).max().unwrap_or(0)
            } else {
                // A row taller than a page is cut between lines: its first lines go.
                let first = |piece: &Piece| piece.lines.first().map_or(0, |line| line.height);
                let whole = row.pieces.iter().map(Piece::height).max().unwrap_or(0);
                if whole + frame > batch.viewport_height {
                    row.pieces.iter().map(first).max().unwrap_or(0)
                } else {
                    whole
                }
            };
            need += content.max(batch.line_height) + frame - RULE;
        }
        let has_content = self.sheet.page.elements.len() > self.sheet.page.repeats.len();
        if has_content && self.sheet.y + need + RULE > batch.viewport_height {
            return self.table_page(table, batch, table.first, false);
        }
        true
    }

    /// Puts the row pending on the page, and on the pages after it if it is taller than a page;
    /// false when the page limit stopped it (the rest of it pending).
    fn place_row(&mut self, table: &mut Table, batch: &mut Batch) -> bool {
        let Some(mut row) = table.pending.pop_front() else { return true };
        let viewport = batch.viewport_height;
        let frame = if row.boxed { 2 * (RULE + PAD_Y) } else { 0 };
        let least = if row.boxed { batch.line_height } else { 0 };
        loop {
            let content = row.pieces.iter().map(Piece::height).max().unwrap_or(0).max(least);
            let height = content + frame;
            let shared = row.boxed && table.framed_on == Some(batch.total) && self.sheet.y >= RULE;
            let top = if shared { self.sheet.y - RULE } else { self.sheet.y };
            let has_content = self.sheet.page.elements.len() > self.sheet.page.repeats.len();
            if top + height <= viewport {
                let above = table.above_for(batch.total, &row);
                let cells = self.put_row(&row, top, content + frame, batch, above);
                table.put(batch.total, &row, cells);
                table.framed_on = row.boxed.then_some(batch.total);
                table.first = false;
                self.sheet.y = top + height + row.gap;
                if row.gap > 0 {
                    table.framed_on = None;
                }
                return true;
            }
            if has_content && height <= viewport {
                // The row goes to the next page whole.
                let keep = table.first;
                let within_limit = self.table_page(table, batch, keep, !row.header);
                if !within_limit {
                    table.pending.push_front(row);
                    return false;
                }
                continue;
            }
            // Taller than the room left on a page: cut between lines.
            let room = viewport - top - frame;
            let fits = |piece: &Piece| piece.lines.iter().take_while(|line| line.dy + line.height <= room).count();
            let mut counts: Vec<usize> = row.pieces.iter().map(fits).collect();
            if counts.iter().all(|count| *count == 0) {
                if has_content {
                    let within_limit = self.table_page(table, batch, table.first, !row.header);
                    if !within_limit {
                        table.pending.push_front(row);
                        return false;
                    }
                    continue;
                }
                // A line taller than the page: it goes on the page alone.
                counts = row.pieces.iter().map(|piece| piece.lines.len().min(1)).collect();
            }
            let pieces = row.pieces.iter_mut().zip(&counts).map(|(piece, count)| {
                let mut lines = piece.lines.split_off(*count);
                let shift = lines.first().map_or(0, |line| line.dy);
                lines.iter_mut().for_each(|line| line.dy -= shift);
                Piece { lines, open_top: true, ..*piece }
            });
            let rest = Row { pieces: pieces.collect(), ..row };
            let shown = (viewport - top).max(content.min(room) + frame);
            let above = table.above_for(batch.total, &row);
            let cells = self.put_row(&row, top, shown, batch, above);
            table.put(batch.total, &row, cells);
            // The next page starts after the words of this one, though the rest of a cell before
            // the last goes on it: a place among the words shown here stays on this page.
            let last = row
                .pieces
                .iter()
                .filter_map(|piece| piece.lines.last()?.info.as_ref())
                .map(|info| *info.words.end())
                .max();
            table.first = false;
            self.sheet.y = viewport;
            row = rest;
            let within_limit = self.table_page(table, batch, false, !row.header);
            if let Some(last) = last {
                self.sheet.floor = self.sheet.floor.max(SourcePos::new(last.spine, last.byte.saturating_add(1)));
            }
            if !within_limit {
                table.pending.push_front(row);
                return false;
            }
        }
    }

    /// Puts the cells of `row` on the page with their top at `top`, their boxes `height` tall;
    /// an open box goes on the boxes of `above` (the cells of the row above on this page) that
    /// it overlaps and that end where it starts, which lose their bottom rule. Returns the
    /// indexes of its boxes in `Page::cells`.
    fn put_row(
        &mut self,
        row: &Row,
        top: i32,
        height: i32,
        batch: &Batch,
        above: Option<Range<usize>>,
    ) -> Range<usize> {
        let (inset_x, inset_y) = if row.boxed { (RULE + PAD_X, RULE + PAD_Y) } else { (0, 0) };
        let first_cell = self.sheet.page.cells.len();
        for piece in &row.pieces {
            if row.boxed {
                let (x, y, width) = (piece.x as i16, top as i16, piece.width.max(0) as u16);
                if piece.open_top
                    && let Some(above) = above.clone().and_then(|above| self.sheet.page.cells.get_mut(above))
                {
                    let (left, right) = (i32::from(x), i32::from(x) + i32::from(width));
                    for cell in above {
                        let overlap =
                            right.min(i32::from(cell.x) + i32::from(cell.width)) - left.max(i32::from(cell.x));
                        if overlap > RULE && i32::from(cell.y) + i32::from(cell.height) - RULE == top {
                            cell.open_bottom = true;
                        }
                    }
                }
                let height = height.max(0) as u16;
                self.sheet.page.cells.push(PageCell {
                    x,
                    y,
                    width,
                    height,
                    open_top: piece.open_top,
                    open_bottom: false,
                });
            }
            for cell_line in &piece.lines {
                let element = PageElement::Line {
                    line: cell_line.line.clone(),
                    x: (piece.x + inset_x) as i16,
                    y: (top + inset_y + cell_line.dy) as i16,
                };
                let index = self.sheet.page.elements.len();
                match cell_line.info.as_ref().filter(|_| !piece.repeat) {
                    Some(info) => {
                        self.sheet.push(element, *info.words.start());
                        if let (Ok(line), Some(marks)) = (u16::try_from(index), info.marks.as_deref()) {
                            let page = &mut self.sheet.page;
                            page.notes.extend(marks.notes.iter().map(|&(word, note)| PageNote { line, word, note }));
                            page.links.extend(marks.links.iter().map(|(first, last, target)| PageLink {
                                line,
                                first: *first,
                                last: *last,
                                target: target.clone(),
                            }));
                        }
                        if let Some(anchors) = self.anchors.as_deref_mut() {
                            let at = super::BlockPage { page: batch.total, index: index as u32 };
                            anchors.bind_line(&info.words, at);
                        }
                    }
                    None => self.sheet.push_repeat(element),
                }
            }
        }
        // The lines of a table never go to the next page with the lines after them.
        self.sheet.tail = Tail::default();
        first_cell..self.sheet.page.cells.len()
    }

    /// Ends the page within a table and starts the next with the header rows again (`repeat`,
    /// for a row that is not one of them); `keep`: the first row of the table goes, and the
    /// heading lines before it go with it. False when the page limit is reached.
    fn table_page(&mut self, table: &mut Table, batch: &mut Batch, keep: bool, repeat: bool) -> bool {
        let len = self.sheet.page.elements.len();
        let cut = self
            .sheet
            .tail
            .heading
            .filter(|_| keep && self.settings.typesetting.keep_with_next)
            .filter(|heading: &Cut| heading.index > 0 && len - heading.index() <= MAX_KEPT_HEADING_LINES);
        let placed = batch.next_page(&mut self.sheet, cut);
        if let Some(moved) = placed.moved {
            self.chapters.moved(moved);
            if let Some(anchors) = self.anchors.as_deref_mut() {
                anchors.moved(moved);
            }
        }
        table.framed_on = None;
        if repeat && !table.header.is_empty() {
            let header = std::mem::take(&mut table.header);
            for row in &header {
                let content = row.pieces.iter().map(Piece::height).max().unwrap_or(0).max(batch.line_height);
                let height = content + 2 * (RULE + PAD_Y);
                let shared = table.framed_on == Some(batch.total) && self.sheet.y >= RULE;
                let top = if shared { self.sheet.y - RULE } else { self.sheet.y };
                self.put_row(row, top, height, batch, None);
                self.sheet.y = top + height;
                table.framed_on = Some(batch.total);
            }
            table.header = header;
        }
        placed.within_limit
    }
}

impl Table {
    /// The boxes an open box of `row` may go on, on the page `page`: those of the last row put
    /// there, if neither is a header row.
    fn above_for(&self, page: u32, row: &Row) -> Option<Range<usize>> {
        let (on, cells) = self.above.as_ref()?;
        (*on == page && !row.header).then(|| cells.clone())
    }

    /// Notes the boxes of the row just put on the page `page`.
    fn put(&mut self, page: u32, row: &Row, cells: Range<usize>) {
        self.above = (!row.header).then_some((page, cells));
    }

    /// Keeps a header row to draw again, as repeated lines without marks, while the header rows
    /// take at most a third of the page.
    fn keep_header(&mut self, row: &Row, viewport_height: u16) {
        let mut kept = row.clone();
        for piece in &mut kept.pieces {
            piece.repeat = true;
            piece.open_top = false;
            piece.lines.iter_mut().for_each(|line| line.info = None);
        }
        self.header.push(kept);
        let tall: i32 = self
            .header
            .iter()
            .map(|row| row.pieces.iter().map(Piece::height).max().unwrap_or(0) + 2 * (RULE + PAD_Y))
            .sum();
        if tall > i32::from(viewport_height) / 3 {
            self.header = Vec::new();
            self.header_rows = 0;
        }
    }

    /// After the complete rows are laid out: the cells of the row open stay, the rest goes; a
    /// row laid out though open (too long for the bounds) goes on in a cell continuing it. The
    /// buffers keep their room: what stays moves to their front.
    fn keep_open_row(&mut self) {
        let laid_out = self.cursor;
        let cut = laid_out == self.cells.len() && self.row_open;
        let continuing = (cut && self.cell_open).then(|| self.cells.last().copied()).flatten();
        let first = self.cells.get(laid_out).map_or(self.items.len(), |cell| cell.first as usize);
        let words = |item: &Item| match *item {
            Item::Word { at, .. } => Some(at),
            _ => None,
        };
        let text_first = self.items[first..].iter().find_map(words).map_or(self.text.len(), |at| at as usize);
        let notes_first = self.items[first..]
            .iter()
            .find_map(|item| if let Item::Note(index) = *item { Some(usize::from(index)) } else { None })
            .unwrap_or(self.notes.len());
        self.items.drain(..first);
        self.text.drain(..text_first);
        self.notes.drain(..notes_first);
        // The links the items kept name, and the one open, numbered again in their order.
        let mut kept = vec![u16::MAX; self.links.len()];
        let mut count = 0u16;
        let open = match self.link {
            Some(OpenLink::Kept(index)) => Some(index),
            _ => None,
        };
        let named =
            self.items.iter().filter_map(|item| if let Item::LinkStart(index) = *item { Some(index) } else { None });
        for index in named.chain(open) {
            if let Some(slot) = kept.get_mut(usize::from(index))
                && *slot == u16::MAX
            {
                (*slot, count) = (count, count + 1);
            }
        }
        let mut ordered: Vec<(u16, LinkTarget)> = kept
            .iter()
            .zip(self.links.drain(..))
            .filter(|(slot, _)| **slot != u16::MAX)
            .map(|(slot, link)| (*slot, link))
            .collect();
        ordered.sort_by_key(|(slot, _)| *slot);
        self.links.extend(ordered.into_iter().map(|(_, link)| link));
        self.url_bytes = self.links.iter().map(url_len).sum();
        for item in &mut self.items {
            match item {
                Item::Word { at, .. } => *at -= text_first as u32,
                Item::LinkStart(index) => *index = kept[usize::from(*index)],
                Item::Note(index) => *index -= notes_first as u16,
                _ => {}
            }
        }
        if let Some(index) = open {
            self.link = Some(OpenLink::Kept(kept[usize::from(index)]));
        }
        self.cells.drain(..laid_out);
        for cell in &mut self.cells {
            cell.first -= first as u32;
            cell.end = cell.end.max(first as u32) - first as u32;
        }
        self.words = self.items.iter().filter(|item| words(item).is_some()).count();
        if let Some(cell) = continuing {
            // The row goes on: its open cell in the same place, its box without a top rule; the
            // link open starts again with its next word.
            self.cells.push(TableCell { first: 0, end: 0, continued: true, ..cell });
            self.cell_words = false;
            self.link_in_cell = false;
        }
        if cut {
            self.cut_row = Some(self.row());
        }
        self.cursor = 0;
        self.complete = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::LinkTarget;

    fn face() -> Face {
        Face {
            style: crate::paginator::Style::Regular,
            size: 0,
            small_caps: false,
            baseline: crate::paginator::Baseline::Normal,
        }
    }

    #[test]
    fn links_without_words_keep_nothing() {
        let mut table = Table::laid_out();
        table.start_cell(Cell::DATA);
        for _ in 0..65_000 {
            table.start_link(LinkTarget::External("http://example.com".into()));
            table.end_link();
        }
        assert_eq!((table.links.len(), table.items.len()), (0, 0));
        // A link with words keeps its target once, across cells, and no more links than words.
        table.start_link(LinkTarget::Start(1));
        table.add_word(b"a", face(), false, SourcePos::new(0, 1));
        table.start_cell(Cell::DATA);
        table.add_word(b"b", face(), false, SourcePos::new(0, 2));
        table.end_link();
        assert_eq!(table.links.len(), 1);
        // A link that is a reference to a note is no link: its target goes.
        table.start_link(LinkTarget::Start(2));
        table.add_word(b"1", face(), false, SourcePos::new(0, 3));
        table.mark_note(NoteId::new(0, "n1"));
        assert_eq!((table.links.len(), table.notes.len()), (1, 1));
        assert!(table.items.iter().filter(|item| matches!(item, Item::LinkStart(_))).count() == 2);
        assert!(table.items.capacity() == MAX_TABLE_ITEMS, "reserved once");
    }
}
