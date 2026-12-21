//! Tables ([`Event::TableStart`](paperust_doc::Event::TableStart)): the cells of a table are kept
//! until the table ends, or until the kept cells reach a bound, then measured and laid out as rows.
//!
//! - **Columns.** Every cell is measured once: the widest word it holds (with the words joined to
//!   it, a word wider than a third of the page counted as a third), its narrowest width, and its
//!   paragraphs each on one line, its widest. A column takes the most of its cells that span it
//!   alone; a cell that spans columns adds what they lack, shared out evenly. If the widest
//!   widths fit the page the columns take them; if only the narrowest do, each column gets its
//!   narrowest width and a share of the rest by what it lacks of its widest; if the narrowest
//!   widths pass the page by at most a quarter, they are squeezed to it (the line breaking then
//!   splits the words that do not fit); otherwise, or when the columns would be narrower than a
//!   line and a half each, the table is laid out as a **list** (below).
//! - **Rows.** A row is as tall as its tallest cell; it goes to the next page whole, unless it
//!   is taller than a page, when it is cut between lines (each cell's lines that fit stay, the
//!   rest go on at the top of the next page in boxes without their top rule). A cell spanning
//!   rows has its words in its first row, which grows to hold them, and boxes without a top rule
//!   below it, so that its frame reads as one. The header rows (the first rows whose cells are
//!   all headers, at most three, and only if they take at most a third of the page) go on a page
//!   only with room for a row under them, and are drawn again at the top of every page the table
//!   goes on to, as repeated lines ([`Page::repeats`](crate::Page::repeats)). A heading right before a table goes to the next
//!   page with its first row ([`Typesetting::keep_with_next`](crate::Typesetting::keep_with_next)).
//! - **The list.** A table too wide for the page: its header rows as one box of their cells,
//!   line under line, then every cell of every other row in a row of its own, the words of its
//!   column's header on its left (in at most two fifths of the width, repeated lines), a little
//!   space between the rows of the table.
//! - **Bounds.** At most [`MAX_TABLE_WORDS`] words of [`MAX_TABLE_TEXT`] bytes in
//!   [`MAX_TABLE_CELLS`] cells are kept, in at most [`MAX_TABLE_COLUMNS`] columns (cells past the
//!   last column join the last cell of their row). When one more would pass them, the complete
//!   rows kept are laid out, their columns or the list chosen from them, and the rest of the
//!   table follows by those columns, row after row; a row too long for the bounds alone is cut
//!   there and goes on in boxes without their top rule. If not even the first row fits the
//!   bounds, the cells kept and the rest of the table are laid out as paragraphs, one a cell.
//! - Cells are laid out left aligned (header cells centred) at the body size, a right-to-left
//!   paragraph from the right of its cell; the columns keep their order from the left.
//!
//! The words keep their positions; the lines of a row go to the page cell after cell, so the
//! words of a page are in the order of the source, but for a row cut between pages, whose later
//! lines of an earlier cell follow the first lines of the cells after it.

use paperust_doc::{Cell, NoteId, SourcePos};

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
/// Most marks of notes, links and line breaks kept besides the words.
const MAX_TABLE_ITEMS: usize = 4 * MAX_TABLE_WORDS;
/// Most header rows drawn again on the pages a table goes on to.
const MAX_HEADER_ROWS: u32 = 3;
/// The rules between cells, and the space between a rule and the text, in pixels.
const RULE: i32 = 1;
const PAD_X: i32 = 4;
const PAD_Y: i32 = 2;
/// The labels of a list take at most this share of its width, in percent.
const LABEL_SHARE: i32 = 40;

/// What a table keeps of its cells, in order.
#[derive(Debug, Clone, Copy)]
enum Item {
    /// A word: `Table::text[at..at + len]` (a marker with its spaces), in its face, joined to
    /// the word before it or not, at its position.
    Word {
        at: u32,
        len: u16,
        face: Face,
        joined: bool,
        pos: SourcePos,
    },
    /// The words after it start a new line of the cell.
    Break,
    /// The words after it are in the link `Table::links[index]`, up to a `LinkEnd`.
    LinkStart(u16),
    LinkEnd,
    /// The word before it refers to the note.
    Note(NoteId),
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
    links: Vec<LinkTarget>,
    words: usize,
    /// The rows started, the row of the last cell, and whether a row and a cell are open.
    rows: u32,
    row_open: bool,
    cell_open: bool,
    /// The cell open has a word since its start or its last break.
    cell_words: bool,
    /// The link open, as an index in `links`.
    link: Option<u16>,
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
    /// The next cell to lay out, and the row being put on the pages (cut by a page end).
    cursor: usize,
    pending: Option<Row>,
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
        Self {
            items: Vec::new(),
            text: Vec::new(),
            cells: Vec::new(),
            links: Vec::new(),
            words: 0,
            rows: 0,
            row_open: false,
            cell_open: false,
            cell_words: false,
            link: None,
            next_column: 0,
            columns: 0,
            covered: Vec::new(),
            complete: 0,
            ended: false,
            mode,
            header_rows: 0,
            header: Vec::new(),
            labels: Vec::new(),
            cursor: 0,
            pending: None,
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
                self.reopen_link();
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
        self.reopen_link();
    }

    /// A link open goes on in the cell that starts.
    fn reopen_link(&mut self) {
        if let Some(link) = self.link {
            self.items.push(Item::LinkStart(link));
        }
    }

    pub(super) fn end_cell(&mut self) {
        if !self.cell_open {
            return;
        }
        if self.link.is_some() {
            self.close_link_item();
        }
        if matches!(self.items.last(), Some(Item::Break)) {
            self.items.pop();
        }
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

    /// Whether a word of `len` bytes fits the bounds.
    pub(super) fn has_room(&self, len: usize) -> bool {
        self.words < MAX_TABLE_WORDS && self.text.len() + len <= MAX_TABLE_TEXT && self.items.len() < MAX_TABLE_ITEMS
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
        let at = self.text.len() as u32;
        self.text.extend_from_slice(word);
        let len = word.len().min(usize::from(u16::MAX)) as u16;
        self.items.push(Item::Word { at, len, face, joined: joined && self.cell_words, pos });
        (self.words, self.cell_words) = (self.words + 1, true);
    }

    /// The words that follow start a new line of the cell open; nothing before its first word.
    pub(super) fn add_break(&mut self) {
        if self.cell_open && self.cell_words && self.items.len() < MAX_TABLE_ITEMS {
            self.items.push(Item::Break);
            self.cell_words = false;
        }
    }

    /// The last word refers to a note; the link open is that reference, no link.
    pub(super) fn mark_note(&mut self, note: NoteId) {
        if self.cell_open && self.items.len() < MAX_TABLE_ITEMS && matches!(self.items.last(), Some(Item::Word { .. }))
        {
            self.items.push(Item::Note(note));
        }
        if self.link.take().is_some() {
            // The words of the link in this cell are in no link.
            let cell_start = self.cells.last().map_or(0, |cell| cell.first as usize);
            if let Some(index) = self.items[cell_start..].iter().rposition(|item| matches!(item, Item::LinkStart(_))) {
                self.items.remove(cell_start + index);
            }
        }
    }

    pub(super) fn start_link(&mut self, target: LinkTarget) {
        self.end_link();
        if self.links.len() >= usize::from(u16::MAX) || self.items.len() >= MAX_TABLE_ITEMS {
            return;
        }
        self.links.push(target);
        let index = (self.links.len() - 1) as u16;
        self.link = Some(index);
        if self.cell_open {
            self.items.push(Item::LinkStart(index));
        }
    }

    pub(super) fn end_link(&mut self) {
        if self.link.take().is_some() && self.cell_open {
            self.close_link_item();
        }
    }

    /// Ends the link of the cell open: a link without words is none.
    fn close_link_item(&mut self) {
        match self.items.last() {
            Some(Item::LinkStart(_)) => {
                self.items.pop();
            }
            _ => self.items.push(Item::LinkEnd),
        }
    }

    /// The text of a word.
    fn word(&self, at: u32, len: u16) -> &[u8] {
        let at = at as usize;
        self.text.get(at..at + usize::from(len)).unwrap_or_default()
    }

    /// The narrowest and widest widths of the text of the items `first..end`: its widest word
    /// (a word as wide as `cap` at most) and its widest paragraph on one line.
    fn widths(&self, first: u32, end: u32, measure: &dyn TextMeasure, cap: i32) -> (i32, i32) {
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
                    chain = if joined { chain + width } else { width };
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
                .with_indent(Some(0));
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
                    Item::Word { at, len, face, joined, pos } => {
                        let before = text.len();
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
                    Item::Note(note) => {
                        if marks {
                            text.mark_note(note);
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
            if table.pending.is_none() {
                if table.cursor >= end {
                    return true;
                }
                let row = self.next_row(table, end, batch, measure);
                table.pending = Some(row);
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
        let (mut narrowest, mut widest) = (vec![0i32; columns], vec![0i32; columns]);
        let mut spanning = Vec::new();
        for cell in cells {
            let (low, high) = table.widths(cell.first, cell.end, measure, cap);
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
        } else if low * 4 <= available * 5 {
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
                    let widest = labels.map(|cell| table.widths(cell.first, cell.end, measure, cap).1).max();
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
        }
    }

    /// The next row to put on the pages, from the cell `table.cursor` on, of the cells before
    /// `end`.
    fn next_row(&self, table: &mut Table, end: usize, batch: &Batch, measure: &dyn TextMeasure) -> Row {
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
                            pieces.push(Piece {
                                x,
                                width: right - x + RULE,
                                open_top: cell.continued,
                                repeat: false,
                                lines,
                            });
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
                row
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
                    let ranges: Vec<(u32, u32)> =
                        table.cells[start..stop].iter().map(|cell| (cell.first, cell.end)).collect();
                    let inner = width - 2 * RULE - 2 * PAD_X;
                    let lines = table.lines(&ranges, inner, false, true, &with);
                    let piece = Piece { x: 0, width, open_top: false, repeat: false, lines };
                    return Row { pieces: vec![piece], boxed: true, gap: batch.line_height / 3, header: true };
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
                    return Row { pieces: vec![piece], boxed: true, gap, header: false };
                }
                let label_box = label + 2 * PAD_X + RULE;
                let inner = width - label_box - 2 * RULE - 2 * PAD_X;
                let lines = table.lines(&[(first.first, first.end)], inner, false, true, &with);
                let pieces = vec![
                    Piece {
                        x: 0,
                        width: label_box + RULE,
                        open_top: first.continued,
                        repeat: true,
                        lines: if first.continued { Vec::new() } else { label_lines.unwrap_or_default() },
                    },
                    Piece { x: label_box, width: width - label_box, open_top: first.continued, repeat: false, lines },
                ];
                Row { pieces, boxed: true, gap, header: false }
            }
            Mode::Text | Mode::Open => {
                table.cursor = start + 1;
                let lines = table.lines(&[(first.first, first.end)], width, false, true, &with);
                let gap = self.settings.paragraph_spacing(batch.line_height);
                Row {
                    pieces: vec![Piece { x: 0, width, open_top: false, repeat: false, lines }],
                    boxed: false,
                    gap,
                    header: false,
                }
            }
        }
    }

    /// Puts the row pending on the page, and on the pages after it if it is taller than a page;
    /// false when the page limit stopped it (the rest of it pending).
    fn place_row(&mut self, table: &mut Table, batch: &mut Batch) -> bool {
        let Some(mut row) = table.pending.take() else { return true };
        let viewport = batch.viewport_height;
        let frame = if row.boxed { 2 * (RULE + PAD_Y) } else { 0 };
        let least = if row.boxed { batch.line_height } else { 0 };
        loop {
            let content = row.pieces.iter().map(Piece::height).max().unwrap_or(0).max(least);
            let height = content + frame;
            let shared = row.boxed && table.framed_on == Some(batch.total) && self.sheet.y >= RULE;
            let top = if shared { self.sheet.y - RULE } else { self.sheet.y };
            let has_content = self.sheet.page.elements.len() > self.sheet.page.repeats.len();
            // A header row goes on a page only with room for a row of the table under the header
            // rows still to come.
            let after = if row.header && table.header_rows > 0 {
                let rows_after = table.header_rows as i32 - table.header.len() as i32 + 1;
                rows_after.max(1) * (batch.line_height + frame - RULE)
            } else {
                0
            };
            if top + height + after <= viewport || (row.header && !has_content && top + height <= viewport) {
                self.put_row(&row, top, content + frame, batch);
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
                    table.pending = Some(row);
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
                        table.pending = Some(row);
                        return false;
                    }
                    continue;
                }
                // A line taller than the page: it goes on the page alone.
                counts = row.pieces.iter().map(|piece| piece.lines.len().min(1)).collect();
            }
            let mut rest = row.clone();
            for ((piece, rest), count) in row.pieces.iter_mut().zip(&mut rest.pieces).zip(&counts) {
                piece.lines.truncate(*count);
                rest.lines.drain(..*count);
                let shift = rest.lines.first().map_or(0, |line| line.dy);
                rest.lines.iter_mut().for_each(|line| line.dy -= shift);
                rest.open_top = true;
            }
            let shown = (viewport - top).max(content.min(room) + frame);
            self.put_row(&row, top, shown, batch);
            table.first = false;
            self.sheet.y = viewport;
            rest.gap = row.gap;
            row = rest;
            let within_limit = self.table_page(table, batch, false, !row.header);
            if !within_limit {
                table.pending = Some(row);
                return false;
            }
        }
    }

    /// Puts the cells of `row` on the page with their top at `top`, their boxes `height` tall.
    fn put_row(&mut self, row: &Row, top: i32, height: i32, batch: &Batch) {
        let (inset_x, inset_y) = if row.boxed { (RULE + PAD_X, RULE + PAD_Y) } else { (0, 0) };
        for piece in &row.pieces {
            if row.boxed {
                let (x, y, width) = (piece.x as i16, top as i16, piece.width.max(0) as u16);
                if piece.open_top {
                    // The box it goes on, right above it on this page, loses its bottom rule.
                    let above = self.sheet.page.cells.iter_mut().rev().find(|cell| {
                        cell.x == x && cell.width == width && i32::from(cell.y) + i32::from(cell.height) - RULE == top
                    });
                    if let Some(above) = above {
                        above.open_bottom = true;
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
                self.put_row(row, top, height, batch);
                self.sheet.y = top + height;
                table.framed_on = Some(batch.total);
            }
            table.header = header;
        }
        placed.within_limit
    }
}

impl Table {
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
    /// row laid out though open (too long for the bounds) goes on in a cell continuing it.
    fn keep_open_row(&mut self) {
        let laid_out = self.cursor;
        let cut = laid_out == self.cells.len() && self.row_open;
        let continuing = (cut && self.cell_open).then(|| self.cells.last().copied()).flatten();
        let (mut items, mut text, mut links) = (Vec::new(), Vec::new(), Vec::new());
        let mut cells = Vec::with_capacity(self.cells.len() - laid_out + 1);
        let mut words = 0;
        // The links of the items kept, numbered again.
        let renumber = |index: u16, links: &mut Vec<LinkTarget>| -> u16 {
            let target = self.links[usize::from(index)].clone();
            match links.iter().position(|known| *known == target) {
                Some(found) => found as u16,
                None => {
                    links.push(target);
                    (links.len() - 1) as u16
                }
            }
        };
        for cell in &self.cells[laid_out..] {
            let first = items.len() as u32;
            for item in &self.items[cell.first as usize..cell.end.max(cell.first) as usize] {
                items.push(match *item {
                    Item::Word { at, len, face, joined, pos } => {
                        let start = text.len() as u32;
                        text.extend_from_slice(self.word(at, len));
                        words += 1;
                        Item::Word { at: start, len, face, joined, pos }
                    }
                    Item::LinkStart(index) => Item::LinkStart(renumber(index, &mut links)),
                    other => other,
                });
            }
            cells.push(TableCell { first, end: items.len() as u32, ..*cell });
        }
        let link = self.link.map(|index| renumber(index, &mut links));
        if let Some(cell) = continuing {
            // The row goes on: its open cell in the same place, its box without a top rule.
            cells.push(TableCell { first: 0, end: 0, continued: true, ..cell });
            if let Some(link) = link {
                items.push(Item::LinkStart(link));
            }
            self.cell_words = false;
        }
        if cut {
            self.cut_row = Some(self.row());
        }
        self.items = items;
        self.text = text;
        self.links = links;
        self.link = link;
        self.cells = cells;
        self.words = words;
        self.cursor = 0;
        self.complete = 0;
    }
}
