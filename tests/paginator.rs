//! The paginator on scripted event sources and a monospace measure.

use std::io;

use paperust_doc::{
    Align, Baseline, Block, Cell, Direction, Event, EventSource, Image, ImageHandle, InlineStyle, Insets, Link,
    Located, MAX_RUN_BYTES, NoteEvents, NoteId, Progress, Role, SourcePos,
};
use paperust_fonts::Style;
use paperust_layout::{
    BlockStyle, ContentParser, LayoutSettings, LinkTarget, LongBlocks, MAX_NOTES_PER_BATCH, MAX_SECTIONS,
    MAX_TABLE_WORDS, Page, PageCell, PageElement, PageLink, PageNote, Paginated, Section, TextMeasure, Typesetting,
};

/// Every character 8 pixels wide, lines 20 pixels apart.
struct Monospace;

impl TextMeasure for Monospace {
    fn text_width(&self, text: &[u8], _style: Style) -> i32 {
        8 * String::from_utf8_lossy(text).chars().count() as i32
    }

    fn space_width(&self) -> i32 {
        8
    }

    fn line_height(&self) -> i32 {
        20
    }

    fn indent_width(&self, level: u8) -> i32 {
        8 * i32::from(level.div_ceil(2))
    }
}

/// An event that owns its text.
#[derive(Debug, Clone)]
enum Owned {
    Language(&'static str),
    Direction(Direction),
    BlockStart(Block),
    Run(String, InlineStyle),
    /// A run with `glue`: its first word goes on the last word of the run before.
    Glued(String, InlineStyle),
    LineBreak,
    SoftBreak,
    Chapter(String),
    ChapterStart,
    TitleStart,
    TitleEnd,
    EmptyLine,
    Marker(String, InlineStyle),
    Image(Image),
    PageBreak,
    BlockEnd,
    SpaceBelow(u16),
    Anchor(&'static str),
    NoteRef(u16, &'static str),
    NoteStart(&'static str),
    NoteEnd,
    /// A link to an id of a file (the start of the file if empty).
    LinkTo(u16, &'static str),
    LinkOut(&'static str),
    LinkEnd,
    Target(&'static str),
    TableStart,
    RowStart,
    CellStart(Cell),
    CellEnd,
    RowEnd,
    TableEnd,
    /// Not an event: the events after it are in the file `spine` of the book.
    Spine(u16),
}

/// A source that plays a list of events, counts its pauses and can fail once. Before each event
/// at an index of `slow` it polls for an abort, as a source does before work that takes long.
/// Its positions are those of a file in which every event takes one byte, a run or a marker the
/// bytes of its text and one more ([`positions`]).
struct Script {
    events: Vec<Owned>,
    next: usize,
    pauses: u32,
    fail_at: Option<usize>,
    slow: Vec<usize>,
    spine: u16,
    byte: u32,
}

impl Script {
    fn new(events: Vec<Owned>) -> Self {
        Self { events, next: 0, pauses: 0, fail_at: None, slow: Vec::new(), spine: 0, byte: 0 }
    }
}

/// The bytes an event takes in the file of a [`Script`].
fn event_len(event: &Owned) -> u32 {
    match event {
        Owned::Run(text, _) | Owned::Glued(text, _) | Owned::Marker(text, _) => text.len() as u32 + 1,
        _ => 1,
    }
}

/// Where a script puts what the pages show: every word (a marker as one word) at the position of
/// its run plus its offset in it, every picture at the position of its event.
#[derive(Debug, Clone, PartialEq)]
enum Content {
    Word(String, SourcePos),
    Picture(SourcePos),
}

/// The content of a script with its positions, and the position of every event.
fn positions(events: &[Owned]) -> (Vec<Content>, Vec<SourcePos>) {
    let (mut content, mut at) = (Vec::new(), Vec::new());
    let (mut spine, mut byte) = (0, 0);
    for event in events {
        if let Owned::Spine(next) = event {
            (spine, byte) = (*next, 0);
            continue;
        }
        let pos = SourcePos::new(spine, byte);
        at.push(pos);
        match event {
            Owned::Run(text, _) | Owned::Glued(text, _) => {
                let mut offset = 0;
                for word in text.split(' ') {
                    if !word.is_empty() {
                        content.push(Content::Word(word.into(), SourcePos::new(spine, byte + offset)));
                    }
                    offset += word.len() as u32 + 1;
                }
            }
            Owned::Marker(text, _) => content.push(Content::Word(text.clone(), pos)),
            Owned::Image(_) => content.push(Content::Picture(pos)),
            _ => {}
        }
        byte += event_len(event);
    }
    (content, at)
}

/// Checks that every page with words or pictures starts at the position of its first one (a
/// page that starts with the end of a hyphenated word at the position of that word), and that
/// the starts never go back. Returns the position of every word and picture with the page of its
/// last piece.
fn assert_starts(events: &[Owned], pages: &[Page]) -> Vec<(SourcePos, usize)> {
    let (content, _) = positions(events);
    let mut placed = Vec::new();
    let mut next = 0;
    // The start of the word whose pieces are placed so far.
    let mut partial = String::new();
    let mut last = SourcePos::START;
    for (index, page) in pages.iter().enumerate() {
        assert!(page.start >= last, "page {index} starts at {:?}, before {last:?}", page.start);
        last = page.start;
        let mut first = true;
        for element in &page.elements {
            let texts: Vec<String> = match element {
                PageElement::Line { line, .. } => line
                    .words
                    .iter()
                    .map(|word| {
                        String::from_utf8_lossy(&word.text).trim_start_matches(['\u{2002}', '\u{2003}']).to_string()
                    })
                    .collect(),
                PageElement::Image { .. } => {
                    let Some(Content::Picture(pos)) = content.get(next) else {
                        panic!("page {index}: a picture where {:?} is", content.get(next))
                    };
                    if std::mem::take(&mut first) {
                        assert_eq!(page.start, *pos, "page {index} starts with a picture");
                    }
                    placed.push((*pos, index));
                    next += 1;
                    continue;
                }
            };
            for text in texts {
                let Some(Content::Word(word, pos)) = content.get(next) else {
                    panic!("page {index}: {text} where {:?} is", content.get(next))
                };
                if std::mem::take(&mut first) {
                    if partial.is_empty() {
                        assert_eq!(page.start, *pos, "page {index} starts with {text} of {word}");
                    } else {
                        // The rest of a word cut by the page starts it at the word, or within it
                        // after the cut of a row.
                        let end = SourcePos::new(pos.spine, pos.byte + word.len() as u32);
                        assert!(*pos <= page.start && page.start <= end, "page {index} starts in {word}");
                    }
                }
                let whole = format!("{partial}{text}");
                if whole == *word {
                    partial.clear();
                    placed.push((*pos, index));
                    next += 1;
                } else if let Some(piece) = whole.strip_suffix('-')
                    && word.starts_with(piece)
                {
                    partial = piece.to_string();
                } else {
                    assert!(word.starts_with(&whole), "page {index}: {text} is no piece of {word}");
                    partial = whole;
                }
            }
        }
    }
    assert!(next == content.len(), "{} of {} words and pictures placed", next, content.len());
    placed
}

impl EventSource for Script {
    fn next_event_or_abort(&mut self, should_abort: &mut dyn FnMut() -> bool) -> io::Result<Option<Located<'_>>> {
        if self.slow.contains(&self.next) && should_abort() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        self.next_event()
    }

    fn next_event(&mut self) -> io::Result<Option<Located<'_>>> {
        if self.fail_at == Some(self.next) {
            self.fail_at = None;
            return Err(io::Error::other("a read error"));
        }
        while let Some(Owned::Spine(spine)) = self.events.get(self.next) {
            (self.spine, self.byte) = (*spine, 0);
            self.next += 1;
        }
        let Some(owned) = self.events.get(self.next) else { return Ok(None) };
        let pos = SourcePos::new(self.spine, self.byte);
        self.byte += event_len(owned);
        self.next += 1;
        let event = match owned {
            Owned::Language(tag) => Event::Language(tag),
            Owned::Direction(direction) => Event::Direction(*direction),
            Owned::BlockStart(block) => Event::BlockStart(*block),
            Owned::Run(text, style) => Event::Run { text: text.as_bytes(), style: *style, glue: false },
            Owned::Glued(text, style) => Event::Run { text: text.as_bytes(), style: *style, glue: true },
            Owned::LineBreak => Event::LineBreak,
            Owned::SoftBreak => Event::SoftBreak,
            Owned::Chapter(title) => Event::Chapter(title),
            Owned::ChapterStart => Event::ChapterStart,
            Owned::TitleStart => Event::TitleStart,
            Owned::TitleEnd => Event::TitleEnd,
            Owned::EmptyLine => Event::EmptyLine,
            Owned::Marker(text, style) => Event::Marker { text: text.as_bytes(), style: *style },
            Owned::Image(image) => Event::Image(*image),
            Owned::PageBreak => Event::PageBreak,
            Owned::BlockEnd => Event::BlockEnd,
            Owned::SpaceBelow(bottom) => Event::SpaceBelow(*bottom),
            Owned::Anchor(id) => Event::Anchor(id),
            Owned::NoteRef(spine, id) => Event::NoteRef { spine: *spine, id },
            Owned::NoteStart(id) => Event::NoteStart(id),
            Owned::NoteEnd => Event::NoteEnd,
            Owned::LinkTo(spine, id) => Event::LinkStart(Link::Internal { spine: *spine, id }),
            Owned::LinkOut(url) => Event::LinkStart(Link::External(url)),
            Owned::LinkEnd => Event::LinkEnd,
            Owned::Target(id) => Event::Target(id),
            Owned::TableStart => Event::TableStart,
            Owned::RowStart => Event::RowStart,
            Owned::CellStart(cell) => Event::CellStart(*cell),
            Owned::CellEnd => Event::CellEnd,
            Owned::RowEnd => Event::RowEnd,
            Owned::TableEnd => Event::TableEnd,
            Owned::Spine(_) => unreachable!("skipped above"),
        };
        Ok(Some(Located { pos, event }))
    }

    fn pause(&mut self) {
        self.pauses += 1;
    }

    fn progress(&self) -> Progress {
        Progress { done: self.next as u64, total: self.events.len() as u64 }
    }
}

fn config() -> LayoutSettings {
    LayoutSettings {
        line_compression: 1.0,
        indent_level: 0,
        spacing_level: 3,
        paragraph_alignment: BlockStyle::Justified,
        hyphenation: true,
        viewport_width: 160,
        viewport_height: 100,
        typesetting: Typesetting::CURRENT,
    }
}

/// Text as a source emits it: runs of at most `MAX_RUN_BYTES`, cut at spaces.
fn runs(text: &str, style: InlineStyle) -> Vec<Owned> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let cut = if rest.len() <= MAX_RUN_BYTES { rest.len() } else { rest[..MAX_RUN_BYTES].rfind(' ').unwrap() + 1 };
        out.push(Owned::Run(rest[..cut].into(), style));
        rest = &rest[cut..];
    }
    out
}

fn paragraph(text: &str) -> Vec<Owned> {
    let mut events = vec![Owned::BlockStart(Block::PARAGRAPH)];
    events.extend(runs(text, InlineStyle::REGULAR));
    events.push(Owned::BlockEnd);
    events
}

/// Lays out a script in batches of `batch` pages.
fn paginate(events: Vec<Owned>, config: LayoutSettings, batch: u32) -> Vec<Page> {
    let mut parser = Paginated::new(Script::new(events), config);
    let mut pages = Vec::new();
    while parser.has_more_content() {
        assert!(parser.parse_pages(&Monospace, &mut |page| pages.push(page), batch, &mut || false));
    }
    pages
}

/// The words of the pages, line by line: `y: word word`.
fn lines(pages: &[Page]) -> Vec<String> {
    let mut out = Vec::new();
    for page in pages {
        for (line, _, y) in page.lines() {
            let words: Vec<_> = line.words.iter().map(|word| String::from_utf8_lossy(&word.text)).collect();
            out.push(format!("{y}: {}", words.join(" ")));
        }
        out.push("--".into());
    }
    out
}

/// A document of many blocks: headings, styled runs, long paragraphs and page breaks.
fn book() -> Vec<Owned> {
    let mut events = vec![Owned::Language("en")];
    for chapter in 0..6 {
        events.push(Owned::BlockStart(Block::new(Role::Heading(1), Align::Center)));
        events.push(Owned::Run(format!("Chapter {chapter}"), InlineStyle::BOLD));
        events.push(Owned::BlockEnd);
        for paragraph in 0..5 {
            events.push(Owned::BlockStart(Block::PARAGRAPH));
            for run in 0..(paragraph * 7 + chapter) % 9 + 1 {
                let style = if run % 3 == 1 { InlineStyle::ITALIC } else { InlineStyle::REGULAR };
                events.push(Owned::Run(" lorem ipsum dolor sit amet, consectetur ".repeat(run % 4 + 1), style));
            }
            events.push(Owned::BlockEnd);
        }
        events.push(Owned::PageBreak);
    }
    events.extend(paragraph(&"word ".repeat(1300)));
    events
}

#[test]
fn the_batch_size_does_not_change_the_pages() {
    let whole = paginate(book(), config(), 0);
    assert!(whole.len() > 50, "{} pages", whole.len());
    for batch in [1, 2, 5, 50] {
        assert_eq!(paginate(book(), config(), batch), whole, "batches of {batch}");
    }
}

#[test]
fn pages_start_at_their_first_word_and_never_go_back() {
    // With hyphenation (pages that start with the end of a word) and without, in any batches.
    for hyphenation in [true, false] {
        let config = LayoutSettings { hyphenation, viewport_width: 104, ..config() };
        for batch in [0, 1, 3] {
            assert_starts(&book(), &paginate(book(), config.clone(), batch));
        }
    }
    let pages = paginate(book(), LayoutSettings { viewport_width: 104, ..config() }, 0);
    let piece_first = pages.iter().filter(|page| {
        page.lines().next().is_some_and(|(line, ..)| {
            let text = String::from_utf8_lossy(&line.words[0].text).into_owned();
            !book().iter().any(|event| matches!(event, Owned::Run(run, _) if run.split(' ').any(|word| word == text)))
        })
    });
    assert!(piece_first.count() > 0, "no page starts with the end of a word");
    // The first word of a page is found in another layout on the last page that starts at or
    // before its position: the page of its last piece.
    let narrow = paginate(book(), LayoutSettings { viewport_width: 104, ..config() }, 0);
    let word_pages = assert_starts(&book(), &narrow);
    for page in &paginate(book(), config(), 0) {
        let holder = narrow.partition_point(|other| other.start <= page.start) - 1;
        let (_, last_piece) = word_pages.iter().find(|(pos, _)| *pos == page.start).unwrap();
        assert_eq!(holder, *last_piece, "the page of the word at {:?}", page.start);
    }
}

/// The starts of the pages of `events` laid out `width` pixels wide, a line per page, with every
/// event at the byte of its index: runs whose text is longer than their place in the file, as a
/// source may expand an entity.
fn squeezed_starts(events: Vec<Owned>, width: u16) -> Vec<u32> {
    let mut script = Script::new(events);
    let settings = LayoutSettings { viewport_width: width, viewport_height: 20, ..config() };
    let mut paginator = paperust_layout::Paginator::new(settings);
    let mut pages = Vec::new();
    struct Squeezed<'a>(&'a mut Script);
    impl EventSource for Squeezed<'_> {
        fn next_event(&mut self) -> io::Result<Option<Located<'_>>> {
            let index = self.0.next as u32;
            let located = self.0.next_event()?;
            Ok(located.map(|located| Located { pos: SourcePos::new(0, index), ..located }))
        }
        fn progress(&self) -> Progress {
            self.0.progress()
        }
    }
    while !paginator.is_finished() {
        assert!(paginator.paginate(
            &mut Squeezed(&mut script),
            &Monospace,
            &mut |page| pages.push(page),
            1,
            &mut || false
        ));
    }
    pages.iter().map(|page| page.start.byte).collect()
}

#[test]
fn a_word_never_goes_before_the_word_before() {
    let events = vec![
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("aaaa bbbb cccc dddd".into(), InlineStyle::REGULAR),
        Owned::Run("eeee".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
    ];
    // "aaaa" at 1, "bbbb" at 6, "cccc" at 11, "dddd" at 16, and "eeee" (at 2) not before 16.
    assert_eq!(squeezed_starts(events, 40), [1, 6, 11, 16, 16]);

    // Nor after the last character split out of a CJK word, nor a picture after it: "aa" at 1,
    // the characters of "中文" at 4 and 7 on one line, then "bb" (at 2) and the picture (at 4)
    // not before 7.
    let events = vec![
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("aa 中文".into(), InlineStyle::REGULAR),
        Owned::Run("bb".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
        picture(1, 8, 8),
    ];
    assert_eq!(squeezed_starts(events, 24), [1, 4, 7, 7]);
}

#[test]
fn every_word_is_on_a_page_once_and_no_line_is_too_wide() {
    let pages = paginate(book(), config(), 3);
    let mut placed = Vec::new();
    for page in &pages {
        for (line, x, y) in page.lines() {
            assert!(i32::from(y) + 20 <= 100, "a line below the page");
            for word in &line.words {
                let width = Monospace.text_width(&word.text, word.style);
                assert!(i32::from(x) + i32::from(word.x) + width <= 160, "{:?} sticks out", word.text);
                placed.push(String::from_utf8_lossy(&word.text).into_owned());
            }
        }
    }
    // Hyphenation splits words into pieces; joined again they are the words of the script.
    let mut joined: Vec<String> = Vec::new();
    for word in placed {
        match joined.last_mut() {
            Some(last) if last.ends_with('-') && !word.starts_with("Chapter") => {
                last.pop();
                last.push_str(&word);
            }
            _ => joined.push(word),
        }
    }
    let mut expected = Vec::new();
    for event in book() {
        if let Owned::Run(text, _) = event {
            expected.extend(text.split(' ').filter(|word| !word.is_empty()).map(str::to_string));
        }
    }
    assert_eq!(joined, expected);
}

#[test]
fn styles_and_alignment_come_from_the_events() {
    let events = vec![
        Owned::BlockStart(Block::new(Role::Heading(2), Align::Center)),
        Owned::Run("Title".into(), InlineStyle::BOLD_ITALIC),
        Owned::BlockEnd,
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("plain".into(), InlineStyle::REGULAR),
        Owned::Run("bold".into(), InlineStyle::BOLD),
        Owned::BlockEnd,
        Owned::BlockStart(Block::new(Role::Quote, Align::Right)),
        Owned::Run("right".into(), InlineStyle::ITALIC),
        Owned::BlockEnd,
    ];
    let pages = paginate(events, LayoutSettings { paragraph_alignment: BlockStyle::Left, ..config() }, 0);
    let lines: Vec<_> = pages[0].lines().map(|(line, _, y)| (line.style, y, line.words.clone())).collect();
    assert_eq!(lines[0].0, BlockStyle::Center);
    assert_eq!(lines[0].2[0].style, Style::BoldItalic);
    // The paragraph spacing of a full line separates the blocks.
    assert_eq!((lines[1].0, lines[1].1), (BlockStyle::Left, 40));
    assert_eq!(lines[1].2.iter().map(|word| word.style).collect::<Vec<_>>(), [Style::Regular, Style::Bold]);
    assert_eq!((lines[2].0, lines[2].1), (BlockStyle::Right, 80));
}

#[test]
fn page_breaks_end_pages_but_never_make_empty_ones() {
    let mut events = vec![Owned::PageBreak];
    events.extend(paragraph("one"));
    events.extend([Owned::PageBreak, Owned::PageBreak]);
    events.extend(paragraph("two"));
    events.push(Owned::PageBreak);
    let pages = paginate(events, config(), 1);
    assert_eq!(lines(&pages), ["0: one", "--", "0: two", "--"]);
}

#[test]
fn a_block_left_open_is_closed_by_the_next_and_runs_outside_blocks_get_one() {
    let events = vec![
        Owned::Run("loose words".into(), InlineStyle::REGULAR),
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("open".into(), InlineStyle::REGULAR),
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("next".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
        Owned::BlockEnd,
    ];
    let pages = paginate(events, config(), 0);
    assert_eq!(lines(&pages), ["0: loose words", "40: open", "80: next", "--"]);
}

#[test]
fn a_right_to_left_direction_turns_the_open_block_and_the_rest() {
    let events = vec![
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("before".into(), InlineStyle::REGULAR),
        Owned::Direction(Direction::Rtl),
        Owned::Run("after".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
        Owned::BlockStart(Block::new(Role::Paragraph, Align::Left)),
        Owned::Run("later".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
    ];
    let pages = paginate(events.clone(), config(), 0);
    let lines: Vec<_> = pages[0].lines().map(|(line, ..)| line.clone()).collect();
    // A right-to-left line is set from the right edge, its Latin words in their order (bidi);
    // a left-aligned block flips to the right.
    assert_eq!(lines[0].words[1].x, 160 - 5 * 8);
    assert_eq!(lines[0].words[0].x, 160 - 5 * 8 - 8 - 6 * 8);
    let version_3 = LayoutSettings { typesetting: Typesetting::VERSION_3, ..config() };
    let lines: Vec<_> = paginate(events.clone(), version_3, 0)[0].lines().map(|(line, ..)| line.clone()).collect();
    // Version 3: the words from the right edge in their order.
    assert_eq!(lines[0].words[0].x, 160 - 6 * 8);
    assert_eq!(lines[1].style, BlockStyle::Right);
}

#[test]
fn the_language_hyphenates_only_with_hyphenation_on() {
    let text = "ab consectetur consectetur consectetur consectetur";
    let with = |language: bool, hyphenation: bool| {
        let mut events = if language { vec![Owned::Language("en")] } else { Vec::new() };
        events.extend(paragraph(text));
        lines(&paginate(events, LayoutSettings { viewport_width: 104, hyphenation, ..config() }, 0))
    };
    let hyphenated = with(true, true);
    assert!(hyphenated.iter().any(|line| line.contains("-")), "{hyphenated:?}");
    assert_ne!(hyphenated, with(false, true));
    assert_eq!(with(true, false), with(false, false));
}

#[test]
fn a_failed_source_or_an_abort_stops_the_batch_and_the_next_one_goes_on() {
    let whole = paginate(book(), config(), 0);

    let mut parser = Paginated::new(Script { fail_at: Some(40), ..Script::new(book()) }, config());
    let mut pages = Vec::new();
    let mut failures = 0;
    while parser.has_more_content() {
        if !parser.parse_pages(&Monospace, &mut |page| pages.push(page), 4, &mut || false) {
            failures += 1;
        }
    }
    assert_eq!(failures, 1);
    assert_eq!(pages, whole);
    // The error stays readable until the next batch.
    let mut parser = Paginated::new(Script { fail_at: Some(3), ..Script::new(book()) }, config());
    assert!(!parser.parse_pages(&Monospace, &mut |_| {}, 0, &mut || false));
    assert_eq!(parser.last_error().map(ToString::to_string).as_deref(), Some("a read error"));
    assert!(parser.parse_pages(&Monospace, &mut |_| {}, 1, &mut || false));
    assert!(parser.last_error().is_none());

    let mut parser = Paginated::new(Script::new(book()), config());
    let mut pages = Vec::new();
    let mut polls = 0u32;
    let mut aborts = 0;
    while parser.has_more_content() {
        let abort = &mut || {
            polls += 1;
            polls.is_multiple_of(97)
        };
        if !parser.parse_pages(&Monospace, &mut |page| pages.push(page), 0, abort) {
            aborts += 1;
        }
    }
    assert!(aborts > 3, "{aborts} aborts");
    assert_eq!(pages, whole);
    assert_eq!(parser.progress(), (book().len() as u64, book().len() as u64));
}

#[test]
fn the_source_is_paused_after_every_batch() {
    let mut source = Script::new(book());
    let mut paginator = paperust_layout::Paginator::new(config());
    let mut batches = 0;
    while !paginator.is_finished() {
        assert!(paginator.paginate(&mut source, &Monospace, &mut |_| {}, 2, &mut || false));
        batches += 1;
    }
    assert_eq!(source.pauses, batches);
}

#[test]
fn a_long_paragraph_is_laid_out_in_pieces_that_indent_again() {
    let pages = paginate(paragraph(&"word ".repeat(1100)), LayoutSettings { indent_level: 2, ..config() }, 0);
    let indented = pages
        .iter()
        .flat_map(Page::lines)
        // The indent is space before the first word of a line.
        .filter(|(line, ..)| line.words.first().is_some_and(|word| word.x > 0))
        .count();
    // Pieces of 512, 512 and 76 words.
    assert_eq!(indented, 3);
    assert!(pages.iter().all(|page| page.elements.iter().all(|element| matches!(element, PageElement::Line { .. }))));
}

#[test]
fn a_line_break_starts_a_new_line_of_the_block_without_spacing() {
    let events = vec![
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("one two".into(), InlineStyle::REGULAR),
        Owned::LineBreak,
        Owned::Run("three".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
        Owned::LineBreak,
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("four".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
    ];
    let pages = paginate(events, config(), 0);
    // A break outside a block does nothing; the paragraph spacing comes after the block only.
    assert_eq!(lines(&pages), ["0: one two", "20: three", "60: four", "--"]);
}

/// A paragraph of `lines` source lines of ten words, with a soft break after each line.
fn lined_paragraph(lines: usize) -> Vec<Owned> {
    let mut events = vec![Owned::BlockStart(Block::PARAGRAPH)];
    for line in 0..lines {
        events.push(Owned::Run(format!("w{line} ").repeat(10), InlineStyle::REGULAR));
        events.push(Owned::SoftBreak);
    }
    events.push(Owned::BlockEnd);
    events
}

/// Lays out a script with a rule for long blocks, in batches of `batch` pages.
fn paginate_long(
    events: Vec<Owned>,
    rule: LongBlocks,
    config: LayoutSettings,
    batch: u32,
) -> (Vec<Page>, Vec<Section>) {
    let mut parser = Paginated::new(Script::new(events), config).with_long_blocks(rule);
    let mut pages = Vec::new();
    while parser.has_more_content() {
        assert!(parser.parse_pages(&Monospace, &mut |page| pages.push(page), batch, &mut || false));
    }
    let sections = parser.sections().to_vec();
    (pages, sections)
}

/// The pages without their starts, to compare the pages of scripts whose positions differ.
fn unplaced(pages: Vec<Page>) -> Vec<Page> {
    pages.into_iter().map(|page| Page { start: SourcePos::START, ..page }).collect()
}

fn indented_lines(pages: &[Page]) -> usize {
    pages
        .iter()
        .flat_map(Page::lines)
        // The indent is space before the first word of a line.
        .filter(|(line, ..)| line.words.first().is_some_and(|word| word.x > 0))
        .count()
}

#[test]
fn a_long_block_keeps_its_last_line_at_soft_breaks_and_is_not_cut() {
    let config = LayoutSettings { indent_level: 2, ..config() };
    let (whole, _) = paginate_long(lined_paragraph(130), LongBlocks::KeepLastLine, config.clone(), 0);
    for batch in [1, 2, 5] {
        assert_eq!(paginate_long(lined_paragraph(130), LongBlocks::KeepLastLine, config.clone(), batch).0, whole);
    }
    // One block: indented once, every word placed once and in order.
    assert_eq!(indented_lines(&whole), 1);
    let words: Vec<String> = whole
        .iter()
        .flat_map(Page::lines)
        .flat_map(|(line, ..)| {
            line.words.iter().map(|word| String::from_utf8_lossy(&word.text).trim_start().to_string())
        })
        .collect();
    let expected: Vec<String> = (0..130).flat_map(|line| vec![format!("w{line}"); 10]).collect();
    assert_eq!(words, expected);
    // The positions go on through the whole block.
    assert_starts(&lined_paragraph(130), &whole);
    // Plain text's rule cuts the block into pieces of 512 words, each indented, and ignores
    // the soft breaks.
    let (cut, _) = paginate_long(lined_paragraph(130), LongBlocks::Cut, config.clone(), 0);
    assert_eq!(indented_lines(&cut), 3);
    let without_breaks: Vec<Owned> =
        lined_paragraph(130).into_iter().filter(|event| !matches!(event, Owned::SoftBreak)).collect();
    assert_eq!(unplaced(paginate_long(without_breaks, LongBlocks::Cut, config, 0).0), unplaced(cut));
}

#[test]
fn a_long_block_takes_every_word_until_a_soft_break() {
    // 700 words in one source line: laid out in windows of 512 words only at the soft break.
    let mut events = vec![Owned::BlockStart(Block::PARAGRAPH)];
    events.extend(runs(&"word ".repeat(700), InlineStyle::REGULAR));
    events.extend([Owned::SoftBreak, Owned::Run("end".into(), InlineStyle::REGULAR), Owned::BlockEnd]);
    let (whole, _) = paginate_long(events.clone(), LongBlocks::KeepLastLine, config(), 0);
    assert_eq!(paginate_long(events.clone(), LongBlocks::KeepLastLine, config(), 1).0, whole);
    // The first window of 512 words ends its line; the last line holds the word after the break.
    let words_so_far: Vec<usize> = whole
        .iter()
        .flat_map(Page::lines)
        .scan(0, |words, (line, ..)| {
            *words += line.words.len();
            Some(*words)
        })
        .collect();
    assert!(words_so_far.contains(&512), "{words_so_far:?}");
    assert_eq!(words_so_far.last(), Some(&701));
    assert_starts(&events, &whole);
}

#[test]
fn chapters_get_the_page_of_the_first_line_of_their_block() {
    let heading = Block::new(Role::Heading(1), Align::Center);
    let mut events = vec![Owned::Chapter("outside a block".into())];
    events.extend(paragraph(&"lorem ipsum ".repeat(30)));
    // Announced before the block's lines are laid out.
    events.extend([
        Owned::BlockStart(heading),
        Owned::Run("One".into(), InlineStyle::BOLD),
        Owned::Chapter("One".into()),
    ]);
    events.push(Owned::BlockEnd);
    events.extend(paragraph(&"dolor sit ".repeat(40)));
    // Announced after a line break laid out its first line.
    events.extend([
        Owned::BlockStart(heading),
        Owned::Run("Two".into(), InlineStyle::BOLD),
        Owned::LineBreak,
        Owned::Run("and more".into(), InlineStyle::BOLD),
        Owned::Chapter("Two and more".into()),
        Owned::BlockEnd,
    ]);
    // A block without lines starts no chapter, nor does the block after it.
    events.extend([Owned::BlockStart(heading), Owned::Chapter("empty".into()), Owned::BlockEnd]);
    events.extend(paragraph("last"));
    let (pages, sections) = paginate_long(events.clone(), LongBlocks::Cut, config(), 0);
    let page_of = |text: &str| {
        pages.iter().position(|page| page.lines().any(|(line, ..)| line.words[0].text.starts_with(text.as_bytes())))
    };
    let expected = [("One", page_of("One")), ("Two and more", page_of("Two"))]
        .map(|(title, page)| Section { page: page.unwrap() as u32, title: title.into() });
    assert_eq!(sections, expected);
    assert!(expected[0].page > 0 && expected[1].page > expected[0].page);
    for batch in [1, 2] {
        assert_eq!(paginate_long(events.clone(), LongBlocks::Cut, config(), batch).1, expected, "batches of {batch}");
    }
}

#[test]
fn the_number_of_chapters_is_capped() {
    let mut events = Vec::new();
    for chapter in 0..MAX_SECTIONS + 10 {
        events.extend([
            Owned::BlockStart(Block::PARAGRAPH),
            Owned::Run(format!("c{chapter}"), InlineStyle::REGULAR),
            Owned::Chapter(format!("c{chapter}")),
            Owned::BlockEnd,
        ]);
    }
    let (_, sections) = paginate_long(events, LongBlocks::Cut, config(), 50);
    assert_eq!(sections.len(), MAX_SECTIONS);
    assert_eq!(sections.last().map(|section| section.title.as_str()), Some("c999"));
}

#[test]
fn the_title_of_a_chapter_past_the_cap_names_no_other() {
    // The chapters start in blocks already on a page (after a line break), and the last one kept
    // has no title.
    let mut events = Vec::new();
    for chapter in 0..=MAX_SECTIONS {
        events.extend([
            Owned::BlockStart(Block::PARAGRAPH),
            Owned::Run(format!("w{chapter}"), InlineStyle::REGULAR),
            Owned::LineBreak,
        ]);
        match chapter {
            _ if chapter < MAX_SECTIONS - 1 => events.push(Owned::Chapter(format!("c{chapter}"))),
            _ if chapter == MAX_SECTIONS - 1 => events.push(Owned::Chapter(String::new())),
            _ => events.extend([
                Owned::Chapter(String::new()),
                Owned::TitleStart,
                Owned::Run("intruder".into(), InlineStyle::BOLD),
                Owned::TitleEnd,
            ]),
        }
        events.push(Owned::BlockEnd);
    }
    let (_, sections) = paginate_long(events, LongBlocks::Cut, config(), 50);
    assert_eq!(sections.len(), MAX_SECTIONS);
    assert_eq!(sections.last().map(|section| section.title.as_str()), Some(""));
}

#[test]
fn an_abort_is_polled_every_twenty_soft_breaks_even_without_other_events() {
    // A source that drops the words of many lines: soft breaks and nothing else.
    let events = vec![Owned::SoftBreak; 10_000];
    let mut parser = Paginated::new(Script::new(events), config());
    let mut polls = 0u32;
    assert!(!parser.parse_pages(&Monospace, &mut |_| {}, 0, &mut || {
        polls += 1;
        true
    }));
    assert_eq!(polls, 1);
    assert_eq!(parser.progress(), (20, 10_000), "stopped after twenty lines");

    let mut parser = Paginated::new(Script::new(vec![Owned::SoftBreak; 10_000]), config());
    let mut polls = 0u32;
    assert!(parser.parse_pages(&Monospace, &mut |_| {}, 0, &mut || {
        polls += 1;
        false
    }));
    assert!(polls >= 10_000 / 20, "{polls} polls");
}

/// A paragraph of one-word runs, as FB2 gives them.
fn word_runs(words: usize) -> Vec<Owned> {
    let mut events = vec![Owned::BlockStart(Block::PARAGRAPH)];
    events.extend((0..words).map(|word| Owned::Run(format!("w{word}"), InlineStyle::REGULAR)));
    events.push(Owned::BlockEnd);
    events
}

#[test]
fn a_moving_mark_lays_out_complete_lines_as_the_words_come() {
    let config = LayoutSettings { indent_level: 2, ..config() };
    let (whole, _) = paginate_long(word_runs(1300), LongBlocks::MovingMark, config.clone(), 0);
    for batch in [1, 2, 5] {
        assert_eq!(paginate_long(word_runs(1300), LongBlocks::MovingMark, config.clone(), batch).0, whole);
    }
    // One block, every word once and in order.
    assert_eq!(indented_lines(&whole), 1);
    let words: Vec<String> = whole
        .iter()
        .flat_map(Page::lines)
        .flat_map(|(line, ..)| {
            line.words.iter().map(|word| String::from_utf8_lossy(&word.text).trim_start().to_string())
        })
        .collect();
    assert_eq!(words, (0..1300).map(|word| format!("w{word}")).collect::<Vec<_>>());
    // With short last lines the mark stays at 512 words: as a soft break after every word.
    let mut lined = vec![Owned::BlockStart(Block::PARAGRAPH)];
    for word in 0..1300 {
        lined.extend([Owned::Run(format!("w{word}"), InlineStyle::REGULAR), Owned::SoftBreak]);
    }
    lined.push(Owned::BlockEnd);
    assert_eq!(unplaced(paginate_long(lined, LongBlocks::KeepLastLine, config.clone(), 0).0), unplaced(whole.clone()));
    // Words of a run are checked one by one; the rest of the run waits for the layout.
    let mut runs = vec![Owned::BlockStart(Block::PARAGRAPH)];
    runs.extend((0..130).map(|run| {
        Owned::Run(
            (run * 10..run * 10 + 10).map(|word| format!("w{word}")).collect::<Vec<_>>().join(" "),
            InlineStyle::REGULAR,
        )
    }));
    runs.push(Owned::BlockEnd);
    assert_eq!(unplaced(paginate_long(runs, LongBlocks::MovingMark, config, 3).0), unplaced(whole));
}

/// Lays out a script with a rule for long blocks in one batch; the pages and the polls for an
/// abort, of which the line breaking makes a few per layout.
fn polls_of(events: Vec<Owned>, rule: LongBlocks, config: LayoutSettings) -> (Vec<Page>, u32) {
    let mut parser = Paginated::new(Script::new(events), config).with_long_blocks(rule);
    let (mut pages, mut polls) = (Vec::new(), 0);
    assert!(parser.parse_pages(&Monospace, &mut |page| pages.push(page), 0, &mut || {
        polls += 1;
        false
    }));
    (pages, polls)
}

#[test]
fn a_moving_mark_moves_past_a_last_line_of_a_window() {
    // A page wide enough for 500 words in a line: the first layout, at 512 words, keeps them all
    // as the last line. The mark then moves on by 512 words, so the block is not laid out again
    // at the next word (as a mark left at 512, or a soft break after every word, does), with the
    // same lines: the windows of the line breaking start at the same words.
    let wide = LayoutSettings { viewport_width: 20_000, viewport_height: 400, ..config() };
    let (pages, polls) = polls_of(word_runs(1300), LongBlocks::MovingMark, wide.clone());
    let lines: Vec<_> = pages.iter().flat_map(Page::lines).map(|(line, ..)| line.words.len()).collect();
    assert_eq!(lines, [512, 498, 290]);
    assert_eq!(paginate_long(word_runs(1300), LongBlocks::MovingMark, wide.clone(), 1).0, pages);
    let mut lined = vec![Owned::BlockStart(Block::PARAGRAPH)];
    for word in 0..1300 {
        lined.extend([Owned::Run(format!("w{word}"), InlineStyle::REGULAR), Owned::SoftBreak]);
    }
    lined.push(Owned::BlockEnd);
    let (every_word, many_polls) = polls_of(lined, LongBlocks::KeepLastLine, wide);
    assert_eq!(every_word, pages);
    assert!(polls + 30 < many_polls, "{polls} polls against {many_polls}");
}

#[test]
fn an_empty_line_moves_the_next_line_down() {
    let events = vec![
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("one".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
        Owned::EmptyLine,
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("two".into(), InlineStyle::REGULAR),
        // Inside a block: the words so far are laid out, the block goes on indented again.
        Owned::EmptyLine,
        Owned::Run("three".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
    ];
    let config = LayoutSettings { indent_level: 2, viewport_height: 200, ..config() };
    let pages = paginate(events, config, 0);
    assert_eq!(lines(&pages), ["0: one", "60: two", "100: three", "--"]);
    // Each indented by an em.
    assert!(pages.iter().flat_map(Page::lines).all(|(line, ..)| line.words[0].x == 8));
}

#[test]
fn a_marker_is_one_word_with_its_spaces() {
    let events = vec![
        Owned::Marker("[Image: a b c]".into(), InlineStyle::ITALIC),
        Owned::Run("after it".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
    ];
    let pages = paginate(events, config(), 0);
    let words: Vec<_> = pages[0].lines().flat_map(|(line, ..)| line.words.clone()).collect();
    assert_eq!(words[0].text, b"[Image: a b c]");
    assert_eq!(words[0].style, Style::Italic);
    assert_eq!(words.len(), 3);
}

fn picture(handle: u64, width: u16, height: u16) -> Owned {
    Owned::Image(Image { handle: ImageHandle(handle), width, height })
}

/// The pages as text: lines as `y: words`, pictures as `[path w x h at x,y]`.
fn elements(pages: &[Page]) -> Vec<String> {
    let mut out = Vec::new();
    for page in pages {
        for element in &page.elements {
            out.push(match element {
                PageElement::Line { line, y, .. } => {
                    let words: Vec<_> = line.words.iter().map(|word| String::from_utf8_lossy(&word.text)).collect();
                    format!("{y}: {}", words.join(" "))
                }
                PageElement::Image { path, x, y, width, height } => format!("[{path} {width}x{height} at {x},{y}]"),
            });
        }
        out.push("--".into());
    }
    out
}

#[test]
fn pictures_are_placed_as_the_html_and_fb2_fillers_placed_them() {
    let mut events = paragraph("before");
    // Fits below the text, centred, a line of space below it.
    events.push(picture(1, 100, 30));
    // Does not fit below it: on the next page, the text after it below.
    events.push(picture(2, 160, 40));
    events.extend(paragraph("after"));
    // Taller than half the page: on a page of its own, centred on it.
    events.push(picture(3, 60, 70));
    // A picture in a paragraph splits it.
    events.extend([
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("left".into(), InlineStyle::REGULAR),
        picture(4, 20, 20),
        Owned::Run("right".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
    ]);
    let pages = paginate(events.clone(), config(), 0);
    assert_eq!(
        elements(&pages),
        [
            "0: before",
            "[0000000000000001 100x30 at 30,40]",
            "--",
            "[0000000000000002 160x40 at 0,0]",
            "60: after",
            "--",
            "[0000000000000003 60x70 at 50,15]",
            "--",
            "0: left",
            "[0000000000000004 20x20 at 70,20]",
            "60: right",
            "--",
        ]
    );
    for batch in [1, 2] {
        assert_eq!(paginate(events.clone(), config(), batch), pages, "batches of {batch}");
    }
    // The application names the files.
    let mut parser =
        Paginated::new(Script::new(events), config()).with_image_names(|handle| format!("/images/{}.bmp", handle.0));
    let mut named = Vec::new();
    while parser.has_more_content() {
        assert!(parser.parse_pages(&Monospace, &mut |page| named.push(page), 0, &mut || false));
    }
    assert_eq!(elements(&named)[1], "[/images/1.bmp 100x30 at 30,40]");
}

#[test]
fn a_tall_picture_below_empty_space_leaves_an_empty_page() {
    // An empty line at the top of a page: the space counts, so the tall picture goes to the next
    // page and the page it leaves is emitted empty, as the fillers before the paginator did.
    let events = vec![Owned::EmptyLine, picture(5, 60, 70), Owned::EmptyLine, picture(6, 60, 70)];
    let pages = paginate(events, config(), 0);
    assert_eq!(
        elements(&pages),
        ["--", "[0000000000000005 60x70 at 50,15]", "--", "--", "[0000000000000006 60x70 at 50,15]", "--"]
    );
}

#[test]
fn a_page_break_starts_at_the_top_even_on_an_empty_page() {
    let mut events = vec![Owned::EmptyLine, Owned::EmptyLine, Owned::PageBreak];
    events.extend(paragraph("top"));
    let pages = paginate(events, config(), 0);
    assert_eq!(lines(&pages), ["0: top", "--"]);
}

fn heading(text: &str) -> Vec<Owned> {
    vec![
        Owned::BlockStart(Block::new(Role::Heading(1), Align::Center)),
        Owned::Run(text.into(), InlineStyle::BOLD),
        Owned::BlockEnd,
    ]
}

#[test]
fn chapters_start_where_they_are_announced_and_titles_name_them() {
    let mut events = vec![Owned::ChapterStart];
    events.extend(paragraph(&"lorem ipsum ".repeat(30)));
    // Two chapters that start with nothing between them (a section that opens with a section)
    // are one; a title of two blocks names it.
    events.extend([Owned::ChapterStart, Owned::PageBreak, Owned::ChapterStart, Owned::PageBreak, Owned::TitleStart]);
    events.extend(heading("Part"));
    events.extend(heading("one"));
    events.push(Owned::TitleEnd);
    events.extend(paragraph(&"dolor sit ".repeat(40)));
    // A second title of the chapter, and words after a title, name nothing.
    events.push(Owned::TitleStart);
    events.extend(heading("Again"));
    events.push(Owned::TitleEnd);
    events.extend(heading("after"));
    // A chapter without text, at the end: on the page after the last.
    events.extend([Owned::ChapterStart, Owned::PageBreak]);
    let (pages, sections) = paginate_long(events.clone(), LongBlocks::MovingMark, config(), 0);
    let page_of = |text: &str| {
        pages.iter().position(|page| page.lines().any(|(line, ..)| line.words[0].text.starts_with(text.as_bytes())))
    };
    let part = page_of("Part").unwrap() as u32;
    assert_eq!(
        sections,
        [
            Section { page: 0, title: String::new() },
            Section { page: part, title: "Part one".into() },
            Section { page: pages.len() as u32, title: String::new() },
        ]
    );
    // A chapter without a title takes the next title; a title before any chapter names none.
    let mut untitled = vec![Owned::TitleStart];
    untitled.extend(heading("Book"));
    untitled.extend([Owned::TitleEnd, Owned::ChapterStart]);
    untitled.extend(paragraph("text"));
    untitled.push(Owned::TitleStart);
    untitled.extend(heading("Late"));
    untitled.push(Owned::TitleEnd);
    assert_eq!(
        paginate_long(untitled, LongBlocks::MovingMark, config(), 0).1,
        [Section { page: 0, title: "Late".into() }]
    );
    // A batch that ends at the page break already lists the chapter after it.
    let mut parser = Paginated::new(Script::new(events), config()).with_long_blocks(LongBlocks::MovingMark);
    let mut count = 0;
    while count < part {
        assert!(parser.parse_pages(&Monospace, &mut |_| count += 1, 1, &mut || false));
    }
    assert_eq!(parser.sections().len(), 2);
    assert_eq!(parser.sections()[1].page, part);
}

#[test]
fn a_source_stopped_in_a_slow_event_goes_on_in_the_next_batch() {
    let whole = paginate(book(), config(), 0);
    let mut script = Script::new(book());
    script.slow = (0..book().len()).collect();
    let mut parser = Paginated::new(script, config());
    let mut pages = Vec::new();
    let (mut polls, mut interrupted) = (0u32, 0);
    while parser.has_more_content() {
        // Ever rarer stops, so that the work gets through.
        let stopped = !parser.parse_pages(&Monospace, &mut |page| pages.push(page), 3, &mut || {
            polls += 1;
            polls.is_power_of_two()
        });
        // A stop is an abort, not an error of the source.
        assert!(parser.last_error().is_none());
        if stopped {
            interrupted += 1;
        }
    }
    assert!(interrupted > 3, "{interrupted} stops");
    assert_eq!(pages, whole);
}

/// Lays out a script by the rules of HTML in batches of `batch` pages.
fn paginate_html(events: Vec<Owned>, batch: u32) -> (Vec<Page>, Paginated<Script>) {
    let mut parser =
        Paginated::new(Script::new(events), config()).with_html_blocks().with_long_blocks(LongBlocks::MarkAtSoftBreak);
    let mut pages = Vec::new();
    while parser.has_more_content() {
        assert!(parser.parse_pages(&Monospace, &mut |page| pages.push(page), batch, &mut || false));
    }
    (pages, parser)
}

/// The lines of the pages with their places: `x,y: words`.
fn placed_lines(pages: &[Page]) -> Vec<String> {
    let mut out = Vec::new();
    for page in pages {
        for element in &page.elements {
            if let PageElement::Line { line, x, y, .. } = element {
                let words: Vec<_> = line.words.iter().map(|word| String::from_utf8_lossy(&word.text)).collect();
                out.push(format!("{x},{y}: {}", words.join(" ")));
            }
        }
        out.push("--".into());
    }
    out
}

#[test]
fn html_blocks_take_their_insets_and_the_space_below() {
    let inset = Insets { top: 10, bottom: 0, left: 16, right: 24 };
    let events = vec![
        Owned::BlockStart(Block::PARAGRAPH.with_insets(inset)),
        Owned::Run("one two three four five six".into(), InlineStyle::REGULAR),
        Owned::SpaceBelow(7),
        Owned::BlockEnd,
        // A block that starts before any word restyles the open one instead of closing it.
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::BlockStart(Block::new(Role::Paragraph, Align::Right)),
        Owned::Run("seven".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
    ];
    let (pages, _) = paginate_html(events, 0);
    // Top inset once, lines between the side insets (120 pixels wide), then the bottom inset
    // and the space between paragraphs.
    assert_eq!(placed_lines(&pages), ["16,10: one two three", "16,30: four five six", "0,77: seven", "--"]);
}

#[test]
fn html_parts_bind_their_anchors_and_end_on_a_page_of_their_own() {
    let mut events = vec![Owned::Anchor("top")];
    events.extend(paragraph("first"));
    events.push(Owned::PageBreak);
    events.push(Owned::Spine(1));
    events.push(Owned::BlockStart(Block::PARAGRAPH));
    events.push(Owned::BlockEnd);
    // Waits for the page of what follows it: none in this file.
    events.push(Owned::Anchor("end"));
    events.push(Owned::PageBreak);
    events.push(Owned::Spine(3));
    events.extend(paragraph("second"));
    events.push(Owned::Anchor("top"));
    events.extend(paragraph(&"word ".repeat(40)));
    for batch in [0, 1, 2] {
        let (pages, parser) = paginate_html(events.clone(), batch);
        let paginator = parser.paginator();
        assert_eq!(
            lines(&pages)[..5],
            ["0: first", "--", "--", "0: second", "40: word word word word"],
            "batch {batch}"
        );
        assert_eq!(
            [paginator.anchor_page(0, "top"), paginator.anchor_page(1, "end"), paginator.anchor_page(3, "top")],
            [Some(0), Some(1), Some(2)]
        );
        // A file skipped starts where the next one does.
        let starts: Vec<_> = (0..5).map(|spine| paginator.part_start(spine)).collect();
        assert_eq!(starts, [Some(0), Some(1), Some(2), Some(2), None]);
        // An empty page that ends a file starts at the page break that ends it.
        let (_, at) = positions(&events);
        assert_eq!(pages[1].start, at[at.iter().rposition(|pos| pos.spine == 1).unwrap()]);
        assert_starts(&events, &pages);
        assert_eq!(paginator.parts_done(), 4);
        assert_eq!(paginator.page_count() as usize, pages.len());
    }
}

#[test]
fn html_blocks_lay_out_alike_in_any_batches() {
    // Long blocks of long words: the line breaking runs past the page limit.
    let mut events = Vec::new();
    for words in [3usize, 90, 400] {
        events.push(Owned::BlockStart(Block::PARAGRAPH));
        for word in 0..words {
            events.push(Owned::Run(format!("w{}{} ", word, "x".repeat(word % 13)), InlineStyle::REGULAR));
            if word % 7 == 6 {
                events.push(Owned::SoftBreak);
            }
        }
        events.push(Owned::BlockEnd);
    }
    let (whole, _) = paginate_html(events.clone(), 0);
    assert!(whole.len() > 20, "{} pages", whole.len());
    for batch in [1, 2, 3, 7] {
        assert_eq!(paginate_html(events.clone(), batch).0, whole, "batches of {batch}");
    }
}

/// Paragraphs of `lines` lines each (four words of four letters fill a line of the test
/// layout), the first word of each telling its paragraph and line.
fn paragraphs(lines: &[usize]) -> Vec<Owned> {
    let mut events = Vec::new();
    for (paragraph_index, count) in lines.iter().enumerate() {
        let words: Vec<String> = (0..count * 4)
            .map(|word| if word % 4 == 0 { format!("p{paragraph_index}l{}", word / 4) } else { "word".into() })
            .collect();
        events.extend(paragraph(&words.join(" ")));
    }
    events
}

/// The first words of the lines of each page.
fn line_starts(pages: &[Page]) -> Vec<Vec<String>> {
    pages
        .iter()
        .map(|page| page.lines().map(|(line, ..)| String::from_utf8_lossy(&line.words[0].text).into_owned()).collect())
        .collect()
}

/// Five lines fill a page of the test layout, a full line of space between paragraphs.
#[test]
fn widows_and_orphans_go_to_the_next_page_with_a_line() {
    let off = LayoutSettings { typesetting: Typesetting { widows_orphans: false, ..Typesetting::CURRENT }, ..config() };
    // An orphan: the first line of the second paragraph alone at the bottom of the first page.
    let events = paragraphs(&[3, 3]);
    assert_eq!(
        line_starts(&paginate(events.clone(), off.clone(), 0)),
        [vec!["p0l0", "p0l1", "p0l2", "p1l0"], vec!["p1l1", "p1l2"]]
    );
    assert_eq!(
        line_starts(&paginate(events, config(), 0)),
        [vec!["p0l0", "p0l1", "p0l2"], vec!["p1l0", "p1l1", "p1l2"]]
    );
    // A widow: the last line of a paragraph alone at the top of the next page.
    let events = paragraphs(&[6]);
    assert_eq!(
        line_starts(&paginate(events.clone(), off.clone(), 0)),
        [vec!["p0l0", "p0l1", "p0l2", "p0l3", "p0l4"], vec!["p0l5"]]
    );
    assert_eq!(
        line_starts(&paginate(events, config(), 0)),
        [vec!["p0l0", "p0l1", "p0l2", "p0l3"], vec!["p0l4", "p0l5"]]
    );
    // Both: a paragraph of two lines that the page break would split goes to the next page whole.
    let events = paragraphs(&[3, 2]);
    assert_eq!(line_starts(&paginate(events, config(), 0)), [vec!["p0l0", "p0l1", "p0l2"], vec!["p1l0", "p1l1"]]);
    // A paragraph longer than a page: its last line takes one along at the last break.
    let events = paragraphs(&[1, 9]);
    let pages = paginate(events.clone(), config(), 0);
    let expected = [vec!["p0l0", "p1l0", "p1l1", "p1l2"], vec!["p1l3", "p1l4", "p1l5", "p1l6"], vec!["p1l7", "p1l8"]];
    assert_eq!(line_starts(&pages), expected);
    // In any batches, and every page starts at its first word.
    for batch in [1, 2, 3] {
        assert_eq!(paginate(events.clone(), config(), batch), pages, "batches of {batch}");
    }
    assert_starts(&events, &pages);
    // A page of one paragraph keeps its lines: nothing stays behind to go.
    let short = LayoutSettings { viewport_height: 40, ..config() };
    assert_eq!(line_starts(&paginate(paragraphs(&[3]), short, 0)), [vec!["p0l0", "p0l1"], vec!["p0l2"]]);
}

/// A chapter and an anchor go with the line they are on to the next page.
#[test]
fn chapters_and_anchors_go_with_their_lines() {
    let mut events = paragraphs(&[3]);
    events.push(Owned::BlockStart(Block::PARAGRAPH));
    events.push(Owned::Anchor("here"));
    events.extend(runs(&["p1l0 word word word"; 3].join(" "), InlineStyle::REGULAR));
    events.push(Owned::Chapter("One".into()));
    events.push(Owned::BlockEnd);
    for batch in [0, 1, 2] {
        let mut source = Script::new(events.clone());
        let mut paginator = paperust_layout::Paginator::new(config()).with_html_blocks();
        let mut pages = Vec::new();
        while !paginator.is_finished() {
            assert!(paginator.paginate(&mut source, &Monospace, &mut |page| pages.push(page), batch, &mut || false));
        }
        assert_eq!(line_starts(&pages)[1][0], "p1l0", "the orphan went to the next page");
        assert_eq!(paginator.sections(), [Section { page: 1, title: "One".into() }]);
        assert_eq!(paginator.anchor_page(0, "here"), Some(1), "batches of {batch}");
    }
}

/// Five lines fill a page of the test layout, a full line of space between blocks.
#[test]
fn a_heading_goes_to_the_next_page_with_the_block_after_it() {
    let off = LayoutSettings { typesetting: Typesetting { keep_with_next: false, ..Typesetting::CURRENT }, ..config() };
    let with = |before: usize, headings: &[&str], after: usize| {
        let mut events = paragraphs(&[before]);
        for name in headings {
            events.extend(heading(&format!("{name} word word word")));
        }
        events.extend(paragraphs(&[0, after]));
        events
    };
    // The block after the heading starts the next page: the heading goes with it.
    let events = with(3, &["h0"], 2);
    assert_eq!(
        line_starts(&paginate(events.clone(), off.clone(), 0)),
        [vec!["p0l0", "p0l1", "p0l2", "h0"], vec!["p1l0", "p1l1"]]
    );
    assert_eq!(line_starts(&paginate(events, config(), 0)), [vec!["p0l0", "p0l1", "p0l2"], vec!["h0", "p1l0", "p1l1"]]);
    // The orphan rule takes the first line of the block after the heading along: the heading too.
    let events = with(1, &["h0"], 4);
    assert_eq!(
        line_starts(&paginate(events.clone(), off.clone(), 0)),
        [vec!["p0l0", "h0"], vec!["p1l0", "p1l1", "p1l2", "p1l3"]]
    );
    let pages = paginate(events.clone(), config(), 0);
    assert_eq!(line_starts(&pages), [vec!["p0l0"], vec!["h0", "p1l0", "p1l1"], vec!["p1l2", "p1l3"]]);
    for batch in [1, 2] {
        assert_eq!(paginate(events.clone(), config(), batch), pages, "batches of {batch}");
    }
    assert_starts(&events, &pages);
    // Headings in a row go together.
    let events = with(1, &["h0", "h1"], 3);
    assert_eq!(
        line_starts(&paginate(events.clone(), off, 0)),
        [vec!["p0l0", "h0", "h1"], vec!["p1l0", "p1l1", "p1l2"]]
    );
    assert_eq!(
        line_starts(&paginate(events, config(), 0)),
        [vec!["p0l0"], vec!["h0", "h1", "p1l0"], vec!["p1l1", "p1l2"]]
    );
    // A heading of more than four lines is text: it stays.
    let mut events = paragraphs(&[1]);
    events.extend(heading(&["h0 word word word"; 5].join(" ")));
    events.extend(paragraphs(&[0, 1]));
    let tall = LayoutSettings { viewport_height: 160, ..config() };
    let lines = vec!["p0l0", "h0", "word", "word", "word", "word"];
    assert_eq!(line_starts(&paginate(events, tall, 0)), [lines, vec!["p1l0"]]);
    // A page of headings keeps them: nothing stays behind to go.
    let events = with(0, &["h0", "h1", "h2"], 1);
    assert_eq!(line_starts(&paginate(events, config(), 0))[0], ["h0", "h1", "h2"]);
}

/// The first words of the lines with their places in the line: `x word`.
fn first_words(pages: &[Page]) -> Vec<String> {
    pages
        .iter()
        .flat_map(|page| page.lines())
        .map(|(line, _, _)| format!("{} {}", line.words[0].x, String::from_utf8_lossy(&line.words[0].text)))
        .collect()
}

#[test]
fn a_block_indents_by_its_own_indent_or_else_by_the_setting() {
    let block = |align, indent| Owned::BlockStart(Block::new(Role::Paragraph, align).with_indent(indent));
    let mut events = Vec::new();
    for (word, align, indent) in [
        ("setting", Align::Left, None),
        ("own", Align::Left, Some(24)),
        ("none", Align::Left, Some(0)),
        ("centred", Align::Center, Some(24)),
        ("justified", Align::Justify, Some(16)),
    ] {
        events.push(block(align, indent));
        events.push(Owned::Run(format!("{word} a b c d e f g h i j k l"), InlineStyle::REGULAR));
        events.push(Owned::BlockEnd);
    }
    // The setting's indent is 8 pixels here; a block's own replaces it, the first line only.
    let config = LayoutSettings { indent_level: 2, viewport_height: 1000, ..config() };
    let lines = first_words(&paginate(events.clone(), config.clone(), 0));
    assert_eq!(
        lines,
        ["8 setting", "0 g", "24 own", "0 h", "0 none", "0 i", "4 centred", "36 g", "16 justified", "0 e"]
    );
    // Without the setting's indent a block's own still counts.
    let lines = first_words(&paginate(events.clone(), LayoutSettings { indent_level: 0, ..config.clone() }, 0));
    assert_eq!(lines[..4], ["0 setting", "0 g", "24 own", "0 h"]);
    // A block that restyles an empty one before it takes its indent (HTML rules).
    let restyled = vec![
        block(Align::Left, Some(0)),
        block(Align::Left, Some(40)),
        Owned::Run("word".into(), InlineStyle::REGULAR),
    ];
    let mut parser = Paginated::new(Script::new(restyled), config).with_html_blocks();
    let mut pages = Vec::new();
    while parser.has_more_content() {
        assert!(parser.parse_pages(&Monospace, &mut |page| pages.push(page), 0, &mut || false));
    }
    assert_eq!(first_words(&pages), ["40 word"]);
}

#[test]
fn a_block_that_breaks_before_starts_a_page_but_never_an_empty_one_nor_a_part() {
    let breaking = || Owned::BlockStart(Block::PARAGRAPH.with_break_before(true));
    let mut events = vec![breaking(), Owned::Run("first".into(), InlineStyle::REGULAR), Owned::BlockEnd];
    events.extend(paragraph("second"));
    events.extend([breaking(), Owned::Anchor("third"), Owned::Run("third".into(), InlineStyle::REGULAR)]);
    // A block left open and an empty block restyled by a breaking one (HTML rules).
    events.extend([Owned::BlockStart(Block::PARAGRAPH), breaking(), Owned::Run("fourth".into(), InlineStyle::REGULAR)]);
    events.push(Owned::BlockEnd);
    for batch in [0, 1, 2] {
        let pages = paginate(events.clone(), config(), batch);
        assert_eq!(
            lines(&pages),
            ["0: first", "40: second", "--", "0: third", "--", "0: fourth", "--"],
            "batch {batch}"
        );
        assert_starts(&events, &pages);
        let (pages, parser) = paginate_html(events.clone(), batch);
        assert_eq!(
            lines(&pages),
            ["0: first", "40: second", "--", "0: third", "--", "0: fourth", "--"],
            "batch {batch}"
        );
        let paginator = parser.paginator();
        assert_eq!(paginator.parts_done(), 1, "the end of the events ends the only part");
        assert_eq!(paginator.anchor_page(0, "third"), Some(1));
    }
}

#[test]
fn a_break_after_the_last_block_of_a_part_leaves_no_empty_page() {
    let breaking = || Owned::BlockStart(Block::PARAGRAPH.with_break_before(true));
    let mut events = paragraph("first");
    events.extend([breaking(), Owned::Anchor("tail"), Owned::PageBreak]);
    events.extend(paragraph("second"));
    events.extend([breaking(), Owned::BlockEnd]);
    for batch in [0, 1, 2] {
        let (pages, parser) = paginate_html(events.clone(), batch);
        assert_eq!(lines(&pages), ["0: first", "--", "0: second", "--"], "batch {batch}");
        // An anchor after the break is on the last page of its part.
        assert_eq!(parser.paginator().anchor_page(0, "tail"), Some(0), "batch {batch}");
    }
}

/// A monospace font of four sizes, the body text in the second: characters 7, 8, 9 and 10
/// pixels wide, lines 17, 20, 23 and 26 pixels apart (steps of about 15 %, as the built-in
/// reader font).
struct Sized {
    faces: [Mono; 4],
}

struct Mono {
    width: i32,
    height: i32,
}

const BODY: usize = 1;

impl Sized {
    fn new() -> Self {
        Self { faces: [7, 8, 9, 10].map(|width| Mono { width, height: 20 + 3 * (width - 8) }) }
    }
}

impl TextMeasure for Mono {
    fn text_width(&self, text: &[u8], _style: Style) -> i32 {
        self.width * String::from_utf8_lossy(text).chars().count() as i32
    }

    fn space_width(&self) -> i32 {
        self.width
    }

    fn line_height(&self) -> i32 {
        self.height
    }

    fn indent_width(&self, level: u8) -> i32 {
        self.width * i32::from(level.div_ceil(2))
    }
}

impl TextMeasure for Sized {
    fn text_width(&self, text: &[u8], style: Style) -> i32 {
        self.faces[BODY].text_width(text, style)
    }

    fn space_width(&self) -> i32 {
        self.faces[BODY].space_width()
    }

    fn line_height(&self) -> i32 {
        self.faces[BODY].line_height()
    }

    fn indent_width(&self, level: u8) -> i32 {
        self.faces[BODY].indent_width(level)
    }

    fn size_step(&self, from: i8, percent: u16) -> i8 {
        let from = (BODY as i32 + i32::from(from)).clamp(0, 3) as usize;
        let target = f64::from(self.faces[from].height) * f64::from(percent) / 100.0;
        let distance = |face: &Mono| (f64::from(face.height) / target).ln().abs();
        let nearest =
            (0..4).fold(
                from,
                |best, index| {
                    if distance(&self.faces[index]) < distance(&self.faces[best]) { index } else { best }
                },
            );
        nearest as i8 - BODY as i8
    }

    fn at_step(&self, step: i8) -> Option<&dyn TextMeasure> {
        let index = usize::try_from(BODY as i32 + i32::from(step)).ok()?;
        (step != 0).then(|| self.faces.get(index).map(|face| face as &dyn TextMeasure)).flatten()
    }
}

fn paginate_sized(events: Vec<Owned>, config: LayoutSettings, batch: u32) -> Vec<Page> {
    let mut parser = Paginated::new(Script::new(events), config);
    let mut pages = Vec::new();
    while parser.has_more_content() {
        assert!(parser.parse_pages(&Sized::new(), &mut |page| pages.push(page), batch, &mut || false));
    }
    pages
}

/// The words of the pages with their sizes, line by line: `y: word/size word/size`.
fn sized_lines(pages: &[Page]) -> Vec<String> {
    let mut out = Vec::new();
    for page in pages {
        for (line, _, y) in page.lines() {
            let words: Vec<_> = line
                .words
                .iter()
                .map(|word| format!("{}/{}@{}", String::from_utf8_lossy(&word.text), word.size, word.x))
                .collect();
            out.push(format!("{y}: {}", words.join(" ")));
        }
        out.push("--".into());
    }
    out
}

fn heading_of(level: u8, text: &str) -> Vec<Owned> {
    vec![
        Owned::BlockStart(Block::new(Role::Heading(level), Align::Left)),
        Owned::Run(text.into(), InlineStyle::BOLD),
        Owned::BlockEnd,
    ]
}

/// With heading sizes, a heading of level 1 is two sizes up and one of level 2 one size up,
/// each line as tall as its size, the spaces of their size; the others and the body text keep
/// the body size. Without, and with a font of one size, every line is of the body size.
#[test]
fn headings_take_the_sizes_of_their_levels() {
    let mut events = heading_of(1, "Big title");
    events.extend(heading_of(2, "Part"));
    events.extend(heading_of(3, "Section"));
    events.extend(paragraph("text"));
    let sized = LayoutSettings { spacing_level: 0, viewport_width: 300, ..config() };
    let settings = LayoutSettings { typesetting: Typesetting::VERSION_4, ..sized.clone() };
    for batch in [0, 1, 2] {
        assert_eq!(
            sized_lines(&paginate_sized(events.clone(), sized.clone(), batch)),
            ["0: Big/2@0 title/2@40", "26: Part/1@0", "49: Section/0@0", "69: text/0@0", "--"],
            "batch {batch}"
        );
    }
    assert_eq!(
        sized_lines(&paginate_sized(events.clone(), settings, 0)),
        ["0: Big/0@0 title/0@32", "20: Part/0@0", "40: Section/0@0", "60: text/0@0", "--"]
    );
    // One size: the pages are those without heading sizes.
    let monospace = LayoutSettings { typesetting: Typesetting::CURRENT, ..config() };
    assert_eq!(paginate(events.clone(), monospace, 0), paginate(events, config(), 0));
}

/// A block's own size and line height, and a run's size in its block, take the nearest sizes;
/// a line is as tall as its largest word, and as the block's size at least.
#[test]
fn blocks_and_runs_take_the_sizes_the_source_gives() {
    let settings = LayoutSettings { spacing_level: 0, viewport_width: 300, viewport_height: 200, ..config() };
    let small = Block::PARAGRAPH.with_size(Some(87));
    let spaced = Block::PARAGRAPH.with_line_height(Some(180));
    let events = vec![
        Owned::BlockStart(small),
        Owned::Run("small".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("body".into(), InlineStyle::REGULAR),
        Owned::Run("large".into(), InlineStyle { size: 120, ..InlineStyle::REGULAR }),
        Owned::BlockEnd,
        Owned::BlockStart(small),
        Owned::Run("tiny".into(), InlineStyle { size: 80, ..InlineStyle::REGULAR }),
        Owned::BlockEnd,
        Owned::BlockStart(spaced),
        Owned::Run("one two three four five six seven eight nine ten eleven twelve".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
    ];
    let pages = paginate_sized(events, settings, 0);
    assert_eq!(
        sized_lines(&pages),
        [
            "0: small/-1@0",
            "17: body/0@0 large/1@40",
            // A word smaller than the block keeps the line at the block's height.
            "40: tiny/-1@0",
            // 180 % of the size is 150 % of the line height: 30 pixels.
            "57: one/0@0 two/0@38 three/0@76 four/0@130 five/0@176 six/0@222 seven/0@260",
            "87: eight/0@0 nine/0@48 ten/0@88 eleven/0@120 twelve/0@176",
            "--"
        ]
    );
}

/// Small capitals: capitals at the size of the word, lowercase letters as capitals one size
/// smaller, each run a word of the line after the other; the gaps between words stay.
#[test]
fn small_capitals_are_runs_of_two_sizes() {
    let settings = LayoutSettings { spacing_level: 0, viewport_width: 300, ..config() };
    let caps = InlineStyle { small_caps: true, ..InlineStyle::REGULAR };
    let events = vec![
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("Hello World".into(), caps),
        Owned::Run("end".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
    ];
    for batch in [0, 1] {
        let pages = paginate_sized(events.clone(), settings.clone(), batch);
        // "H" 8 px, "ELLO" 4 * 7 px, a space of 8, "W" 8, "ORLD" 28, a space, "end".
        assert_eq!(sized_lines(&pages), ["0: H/0@0 ELLO/-1@8 W/0@44 ORLD/-1@52 end/0@88", "--"], "batch {batch}");
    }
}

/// A run with `glue` goes on the last word: no space and no line break between the two, each
/// part in its own face (a superscript a size down and raised, a bold end of a word, small
/// capitals for part of a word); in version 4 the run started a new word.
#[test]
fn glued_runs_go_on_the_word_before() {
    let settings = LayoutSettings { spacing_level: 0, viewport_width: 300, ..config() };
    let sup = InlineStyle { size: 80, baseline: Baseline::Super, ..InlineStyle::REGULAR };
    let caps = InlineStyle { small_caps: true, ..InlineStyle::REGULAR };
    let events = vec![
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("te".into(), InlineStyle::REGULAR),
        Owned::Glued("2".into(), sup),
        Owned::Run(" bold".into(), InlineStyle::BOLD),
        Owned::Glued("er T".into(), InlineStyle::REGULAR),
        Owned::Glued("he".into(), caps),
        Owned::BlockEnd,
    ];
    for batch in [0, 1] {
        let pages = paginate_sized(events.clone(), settings.clone(), batch);
        // "te" 16 px, "2" 7 px a size down, a space, "bold" 32, "er" 16, a space, "T", "HE"
        // in small capitals a size down.
        assert_eq!(sized_lines(&pages), ["0: te/0@0 2/-1@16 bold/0@31 er/0@63 T/0@87 HE/-1@95", "--"], "batch {batch}");
        let words: Vec<_> = pages[0].lines().flat_map(|(line, ..)| line.words.clone()).collect();
        assert_eq!(words[1].baseline, Baseline::Super);
        assert!(words.iter().all(|word| word.text == b"2" || word.baseline == Baseline::Normal));
    }
    let old = LayoutSettings { typesetting: Typesetting::VERSION_4, ..settings.clone() };
    assert_eq!(
        sized_lines(&paginate_sized(events.clone(), old, 0)),
        ["0: te/0@0 2/-1@24 bold/0@39 er/0@79 T/0@103 HE/-1@119", "--"]
    );
    // A joined word that does not fit goes to the next line with the word it goes on.
    let narrow = LayoutSettings { viewport_width: 40, ..settings };
    let events = vec![
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("ab cd".into(), InlineStyle::REGULAR),
        Owned::Glued("ef".into(), InlineStyle::BOLD),
        Owned::BlockEnd,
    ];
    assert_eq!(sized_lines(&paginate_sized(events, narrow, 0)), ["0: ab/0@0", "20: cd/0@0 ef/0@16", "--"]);
}

/// A book whose paragraphs refer to notes: some at the end of a word cut by markup, some in a
/// word that hyphenation splits, the notes' bodies in the flow between them.
fn noted_book(bodies: bool) -> Vec<Owned> {
    let mut events = vec![Owned::Language("en")];
    for paragraph in 0..40u32 {
        events.push(Owned::BlockStart(Block::PARAGRAPH));
        events
            .push(Owned::Run(" lorem ipsum dolor sit amet, ".repeat(paragraph as usize % 5 + 1), InlineStyle::REGULAR));
        let raised = InlineStyle { baseline: Baseline::Super, ..InlineStyle::REGULAR };
        let id: &'static str = Box::leak(format!("n{paragraph}").into_boxed_str());
        if paragraph % 3 == 0 {
            events.push(Owned::Run("word".into(), InlineStyle::REGULAR));
            events.push(Owned::Glued(format!("{paragraph}"), raised));
        } else {
            events.push(Owned::Run("incomprehensibilities".into(), InlineStyle::ITALIC));
        }
        events.push(Owned::NoteRef(0, id));
        events.push(Owned::Run(" and more words after the reference".into(), InlineStyle::REGULAR));
        events.push(Owned::BlockEnd);
        if bodies {
            events.push(Owned::NoteStart(id));
            if paragraph % 2 == 0 {
                events.extend(paragraph_events(&format!("The note {paragraph} with words of its own")));
                events.push(Owned::PageBreak);
                events.push(Owned::ChapterStart);
            }
            events.push(Owned::NoteEnd);
        }
    }
    events
}

fn paragraph_events(text: &str) -> Vec<Owned> {
    paragraph(text)
}

/// The notes of the pages: the text of each word that refers to one, its page and its note.
fn notes_of(pages: &[Page]) -> Vec<(String, usize, NoteId)> {
    let mut out = Vec::new();
    for (index, page) in pages.iter().enumerate() {
        for &PageNote { line, word, note } in &page.notes {
            let PageElement::Line { line, .. } = &page.elements[usize::from(line)] else { panic!("a note off a line") };
            out.push((String::from_utf8_lossy(&line.words[usize::from(word)].text).into_owned(), index, note));
        }
    }
    out
}

/// The pages without their notes.
fn without_notes(mut pages: Vec<Page>) -> Vec<Page> {
    pages.iter_mut().for_each(|page| page.notes.clear());
    pages
}

/// A reference marks the last word before it, in any batches, whether hyphenation splits it
/// (the last piece carries it) or it was cut by markup; the bodies of notes are left out, so the
/// pages are those of the book without them.
#[test]
fn references_mark_their_word_and_note_bodies_are_left_out() {
    let mut config = config();
    config.viewport_width = 200;
    let pages = paginate(noted_book(true), config.clone(), 0);
    let notes = notes_of(&pages);
    assert_eq!(notes.len(), 40, "every reference marks a word: {notes:?}");
    for (index, (text, _, note)) in notes.iter().enumerate() {
        assert_eq!(*note, NoteId::new(0, &format!("n{index}")));
        if index % 3 == 0 {
            assert_eq!(*text, index.to_string());
        } else {
            assert!("incomprehensibilities".ends_with(text.as_str()), "{text}");
        }
    }
    assert!(notes.iter().any(|(text, ..)| text.len() < "incomprehensibilities".len()), "a split word");
    for batch in [1, 2, 5] {
        assert_eq!(paginate(noted_book(true), config.clone(), batch), pages, "batches of {batch}");
    }
    let plain = paginate(noted_book(false), config.clone(), 0);
    assert_eq!(notes_of(&plain), notes);
    // The bodies place nothing; the pages are those without the notes but for the marks (and
    // the starts, as every event of a script takes a byte).
    let unmarked: Vec<Owned> =
        noted_book(false).into_iter().filter(|event| !matches!(event, Owned::NoteRef(..))).collect();
    let elements = |pages: Vec<Page>| pages.into_iter().map(|page| page.elements).collect::<Vec<_>>();
    assert_eq!(elements(without_notes(plain)), elements(paginate(unmarked, config, 0)));
}

/// A reference after a block's words were laid out, or before any word, marks nothing.
#[test]
fn a_reference_without_a_word_marks_nothing() {
    let events = vec![
        Owned::NoteRef(0, "a"),
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::NoteRef(0, "b"),
        Owned::Run("one two".into(), InlineStyle::REGULAR),
        Owned::NoteRef(0, "c"),
        Owned::NoteRef(0, "d"),
        Owned::BlockEnd,
        Owned::NoteRef(0, "e"),
    ];
    let pages = paginate(events, config(), 0);
    let notes = notes_of(&pages);
    assert_eq!(notes, [("two".to_string(), 0, NoteId::new(0, "d"))], "the last reference of a word holds");
}

/// A book with links: within a paragraph, over line ends and into the next block, two next to
/// each other, one whose words hyphenation splits, one without words, and a raised mark that is
/// a reference to a note.
fn linked_book() -> Vec<Owned> {
    let mut events = vec![Owned::Language("en")];
    for paragraph in 0..30u32 {
        events.push(Owned::BlockStart(Block::PARAGRAPH));
        events.push(Owned::Target("p"));
        events.extend(runs(&"lorem ipsum dolor sit amet ".repeat(paragraph as usize % 4 + 1), InlineStyle::REGULAR));
        match paragraph % 5 {
            0 => {
                events.push(Owned::LinkTo(1, "a"));
                events.push(Owned::Run("see the chapter".into(), InlineStyle::REGULAR));
                events.push(Owned::LinkEnd);
            }
            1 => {
                // Into the next block.
                events.push(Owned::LinkTo(2, ""));
                events.push(Owned::Run("a long link that goes on and on over the lines".into(), InlineStyle::REGULAR));
                events.push(Owned::BlockEnd);
                events.push(Owned::BlockStart(Block::PARAGRAPH));
                events.push(Owned::Run("and into the next paragraph".into(), InlineStyle::REGULAR));
                events.push(Owned::LinkEnd);
            }
            2 => {
                events.push(Owned::LinkOut("https://example.org"));
                events.push(Owned::Run("one".into(), InlineStyle::REGULAR));
                events.push(Owned::LinkEnd);
                events.push(Owned::LinkTo(0, "b"));
                events.push(Owned::Glued("two".into(), InlineStyle::REGULAR));
                events.push(Owned::LinkEnd);
                events.push(Owned::LinkTo(0, "empty"));
                events.push(Owned::LinkEnd);
            }
            3 => {
                events.push(Owned::LinkTo(0, "c"));
                events.push(Owned::Run("incomprehensibilities".into(), InlineStyle::ITALIC));
                events.push(Owned::LinkEnd);
            }
            _ => {
                let raised = InlineStyle { baseline: Baseline::Super, ..InlineStyle::REGULAR };
                events.push(Owned::Run("word".into(), InlineStyle::REGULAR));
                events.push(Owned::LinkTo(0, "n"));
                events.push(Owned::Glued("7".into(), raised));
                events.push(Owned::NoteRef(0, "n"));
                events.push(Owned::LinkEnd);
            }
        }
        events.push(Owned::Run(" and words after".into(), InlineStyle::REGULAR));
        events.push(Owned::BlockEnd);
    }
    events
}

/// The links of the pages: the words of each run, its page and where it leads.
fn links_of(pages: &[Page]) -> Vec<(String, usize, LinkTarget)> {
    let mut out = Vec::new();
    for (index, page) in pages.iter().enumerate() {
        for PageLink { line, first, last, target } in &page.links {
            let PageElement::Line { line, .. } = &page.elements[usize::from(*line)] else {
                panic!("a link off a line")
            };
            let words = &line.words[usize::from(*first)..=usize::from(*last)];
            let text: Vec<_> = words.iter().map(|word| String::from_utf8_lossy(&word.text)).collect();
            out.push((text.join(" "), index, target.clone()));
        }
    }
    out
}

/// The words of links are marked run by run on each line, in any batches, and change nothing
/// else on the pages: those of the book without links but for the marks (and the starts, as
/// every event of a script takes a byte).
#[test]
fn links_mark_their_words_line_by_line() {
    let mut config = config();
    config.viewport_width = 200;
    let pages = paginate(linked_book(), config.clone(), 0);
    let links = links_of(&pages);
    let chapter = LinkTarget::Internal(NoteId::new(1, "a"));
    let start = LinkTarget::Start(2);
    let web = LinkTarget::External("https://example.org".into());
    let two = LinkTarget::Internal(NoteId::new(0, "b"));
    let word = LinkTarget::Internal(NoteId::new(0, "c"));
    let texts = |target: &LinkTarget| {
        links.iter().filter(|(_, _, to)| to == target).map(|(text, ..)| text.as_str()).collect::<Vec<_>>()
    };
    assert_eq!(texts(&chapter).concat().matches("see").count(), 6, "{links:?}");
    assert_eq!(texts(&web), ["one"; 6]);
    assert_eq!(texts(&two), ["two"; 6], "a word cut by two links is in the second");
    let long = texts(&start);
    assert!(long.len() >= 12, "two blocks of several lines: {long:?}");
    assert_eq!(long.join(" ").matches("into").count(), 6, "{long:?}");
    assert_eq!(texts(&word).concat().matches("incomp").count(), 6);
    assert!(texts(&word).iter().any(|text| text.ends_with('-')), "a split word: {links:?}");
    assert!(links.iter().all(|(_, _, to)| *to != LinkTarget::Internal(NoteId::new(0, "empty"))));
    assert!(links.iter().all(|(_, _, to)| *to != LinkTarget::Internal(NoteId::new(0, "n"))), "a note is no link");
    // Also on the lines carried to the next page with a line that did not fit.
    let outside = ["lorem", "ipsum", "dolor", "amet", "after"];
    assert!(links.iter().all(|(text, ..)| outside.iter().all(|word| !text.contains(word))), "{links:?}");
    assert!(pages.iter().any(|page| page.links.first().is_some_and(|link| link.line == 0)), "a page starts in one");
    assert_eq!(notes_of(&pages).len(), 6);
    for batch in [1, 2, 5] {
        assert_eq!(paginate(linked_book(), config.clone(), batch), pages, "batches of {batch}");
    }
    let unlinked: Vec<Owned> = linked_book()
        .into_iter()
        .filter(|event| !matches!(event, Owned::LinkTo(..) | Owned::LinkOut(_) | Owned::LinkEnd | Owned::Target(_)))
        .collect();
    let elements = |pages: Vec<Page>| pages.into_iter().map(|page| page.elements).collect::<Vec<_>>();
    let unmarked = pages.into_iter().map(|page| Page { links: Vec::new(), ..page }).collect();
    assert_eq!(elements(unmarked), elements(paginate(unlinked, config, 0)));
}

/// The index of the notes: each body with the position of its start, a batch at a time, a batch
/// ending once it holds as many as one takes.
#[test]
fn the_notes_found_are_kept_for_an_index() {
    let mut events = paragraph("text");
    for note in 0..150 {
        let id: &'static str = Box::leak(format!("n{note}").into_boxed_str());
        events.extend([Owned::NoteStart(id), Owned::NoteStart("inner"), Owned::NoteEnd, Owned::NoteEnd]);
    }
    let (_, at) = positions(&events);
    let mut parser = Paginated::new(Script::new(events), config()).with_note_index();
    let (mut found, mut batches) = (Vec::new(), 0);
    while parser.has_more_content() {
        assert!(parser.parse_pages(&Monospace, &mut |_| {}, 0, &mut || false));
        let taken = parser.take_notes();
        assert!(taken.len() <= MAX_NOTES_PER_BATCH);
        found.extend(taken);
        batches += 1;
    }
    assert_eq!(batches, 3, "150 notes in batches of 64");
    assert_eq!(found.len(), 150, "nested bodies are not notes of the book");
    for (note, (id, pos)) in found.iter().enumerate() {
        assert_eq!(*id, NoteId::new(0, &format!("n{note}")));
        assert_eq!(*pos, at[3 + 4 * note]);
    }
    // Without the index nothing is kept and the batches do not end for the notes.
    let mut plain = Paginated::new(Script::new(paragraph("text")), config());
    assert!(plain.parse_pages(&Monospace, &mut |_| {}, 0, &mut || false));
    assert!(plain.take_notes().is_empty());
}

/// The events of one note, laid out alone.
#[test]
fn a_note_is_laid_out_alone() {
    let note = NoteEvents::new(Script::new(noted_book(true)), NoteId::new(0, "n4"));
    let mut parser = Paginated::new(note, config());
    let mut pages = Vec::new();
    assert!(parser.parse_pages(&Monospace, &mut |page| pages.push(page), 0, &mut || false));
    assert_eq!(lines(&pages), ["0: The note 4 with", "20: words of its own", "--"]);
}

/// A table of rows of cells, each cell a run; the first row of header cells if `header`.
fn table(rows: &[Vec<String>], header: bool) -> Vec<Owned> {
    let mut events = vec![Owned::TableStart];
    for (index, row) in rows.iter().enumerate() {
        events.push(Owned::RowStart);
        for cell in row {
            events.push(Owned::CellStart(if header && index == 0 { Cell::HEADER } else { Cell::DATA }));
            events.extend(runs(cell, InlineStyle::REGULAR));
            events.push(Owned::CellEnd);
        }
        events.push(Owned::RowEnd);
    }
    events.push(Owned::TableEnd);
    events
}

fn cells(rows: &[&[&str]]) -> Vec<Vec<String>> {
    rows.iter().map(|row| row.iter().map(|cell| cell.to_string()).collect()).collect()
}

/// The settings of the tables: version 6, a page of 240 by 200 pixels.
fn table_config() -> LayoutSettings {
    LayoutSettings {
        viewport_width: 240,
        viewport_height: 200,
        typesetting: Typesetting::VERSION_6,
        hyphenation: false,
        ..config()
    }
}

/// The words of the pages that are not repeated, in order, with their pages.
fn shown_words(pages: &[Page]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for (index, page) in pages.iter().enumerate() {
        for (number, element) in page.elements.iter().enumerate() {
            let PageElement::Line { line, .. } = element else { continue };
            if page.repeats.contains(&(number as u16)) {
                continue;
            }
            out.extend(line.words.iter().map(|word| (String::from_utf8_lossy(&word.text).into_owned(), index)));
        }
    }
    out
}

/// The words of a script, in order.
fn script_words(events: &[Owned]) -> Vec<String> {
    positions(events)
        .0
        .into_iter()
        .filter_map(|content| match content {
            Content::Word(word, _) => Some(word),
            Content::Picture(_) => None,
        })
        .collect()
}

/// Every word of the script once on the pages, in order (a word cut at its column, in pieces),
/// and every page at its first word that is not repeated, the starts never going back.
fn assert_table_pages(events: &[Owned], pages: &[Page]) {
    let shown: String = shown_words(pages).into_iter().map(|(word, _)| word).collect();
    assert_eq!(shown, script_words(events).concat());
    assert_starts(events, &pages.iter().map(without_repeats).collect::<Vec<_>>());
}

/// A page without its repeated lines.
fn without_repeats(page: &Page) -> Page {
    let mut page = page.clone();
    let mut number = 0u16;
    let repeats = std::mem::take(&mut page.repeats);
    page.elements.retain(|_| {
        number += 1;
        !repeats.contains(&(number - 1))
    });
    page.notes.clear();
    page.links.clear();
    page
}

/// The lines of the pages with their places: `x,y: words`, repeated ones marked `*`.
fn framed_lines(pages: &[Page]) -> Vec<String> {
    let mut out = Vec::new();
    for page in pages {
        for (number, element) in page.elements.iter().enumerate() {
            let PageElement::Line { line, x, y } = element else { continue };
            let words: Vec<_> = line.words.iter().map(|word| String::from_utf8_lossy(&word.text)).collect();
            let mark = if page.repeats.contains(&(number as u16)) { "*" } else { "" };
            out.push(format!("{mark}{x},{y}: {}", words.join(" ")));
        }
        out.push("--".into());
    }
    out
}

#[test]
fn a_table_is_laid_out_as_rows_of_framed_cells() {
    let mut events = paragraph("before");
    events.extend(table(&cells(&[&["a", "bb"], &["ccc", "d"]]), false));
    events.extend(paragraph("after"));
    let pages = paginate(events.clone(), table_config(), 0);
    assert_table_pages(&events, &pages);
    // Columns as wide as their widest words, a rule and four pixels on either side of the text;
    // rows of one line with two pixels above and below it, sharing their rules.
    assert_eq!(
        framed_lines(&pages),
        ["0,0: before", "5,43: a", "38,43: bb", "5,68: ccc", "38,68: d", "0,115: after", "--"]
    );
    let cell = |x, y, width| PageCell { x, y, width, height: 26, open_top: false, open_bottom: false };
    assert_eq!(pages[0].cells, [cell(0, 40, 34), cell(33, 40, 26), cell(0, 65, 34), cell(33, 65, 26)]);
    assert!(pages[0].repeats.is_empty());
    // The pages do not depend on the batches.
    for batch in [1, 2, 5] {
        assert_eq!(paginate(events.clone(), table_config(), batch), pages);
    }
}

#[test]
fn columns_share_the_page_by_what_their_words_ask() {
    let long = "lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor";
    let events = table(&cells(&[&["short", long], &["x", long]]), false);
    let pages = paginate(events.clone(), table_config(), 0);
    assert_table_pages(&events, &pages);
    let edges: Vec<(i16, u16)> = pages[0].cells.iter().map(|cell| (cell.x, cell.width)).collect();
    // The first column keeps its widest word; the second takes the rest of the page.
    assert_eq!(edges[0], (0, 50));
    assert_eq!(edges[1].0 + edges[1].1 as i16, 240);
    for (line, _, _) in pages[0].lines() {
        let end = line.words.last().map_or(0, |word| word.x as usize + 8 * word.text.len());
        assert!(end <= 240 - 50 - 9, "a line of the second column within it: {end}");
    }
}

#[test]
fn a_cell_spans_columns_and_rows() {
    let mut events = vec![Owned::TableStart, Owned::RowStart];
    events.extend([
        Owned::CellStart(Cell::DATA.spanning(2, 1)),
        Owned::Run("wide".into(), InlineStyle::REGULAR),
        Owned::CellEnd,
        Owned::CellStart(Cell::DATA.spanning(1, 2)),
        Owned::Run("tall".into(), InlineStyle::REGULAR),
        Owned::CellEnd,
        Owned::RowEnd,
        Owned::RowStart,
    ]);
    for word in ["p", "q"] {
        events.extend([Owned::CellStart(Cell::DATA), Owned::Run(word.into(), InlineStyle::REGULAR), Owned::CellEnd]);
    }
    events.extend([Owned::RowEnd, Owned::RowStart]);
    for word in ["r", "s", "t"] {
        events.extend([Owned::CellStart(Cell::DATA), Owned::Run(word.into(), InlineStyle::REGULAR), Owned::CellEnd]);
    }
    events.extend([Owned::RowEnd, Owned::TableEnd]);
    let pages = paginate(events.clone(), table_config(), 0);
    assert_table_pages(&events, &pages);
    let boxes: Vec<(i16, i16, u16, bool, bool)> =
        pages[0].cells.iter().map(|cell| (cell.x, cell.y, cell.width, cell.open_top, cell.open_bottom)).collect();
    // `wide` over the first two columns, `tall` in the third, whose place in the second row is
    // an empty box without a top rule, and the box of `tall` without its bottom rule; the third
    // row has its three cells.
    assert_eq!(
        boxes,
        [
            (0, 0, 43, false, false),
            (42, 0, 42, false, true),
            (0, 25, 22, false, false),
            (21, 25, 22, false, false),
            (42, 25, 42, true, false),
            (0, 50, 22, false, false),
            (21, 50, 22, false, false),
            (42, 50, 42, false, false)
        ]
    );
}

/// Wherever a table starts on a page, its header row goes with its first row: it is never alone
/// at the bottom of a page, to come again over that row on the next.
#[test]
fn a_header_row_is_never_alone_at_the_bottom_of_a_page() {
    for lines in 0..12 {
        let mut events = paragraphs(&[lines.max(1)][..usize::from(lines > 0)]);
        events.extend(table(&cells(&[&["Head", "Also"], &["body", "more"], &["body", "more"]]), true));
        let pages = paginate(events.clone(), table_config(), 0);
        assert_table_pages(&events, &pages);
        let shown = shown_words(&pages);
        let page_of = |word: &str| shown.iter().find(|(shown, _)| shown == word).map(|(_, page)| *page);
        assert_eq!(page_of("Head"), page_of("body"), "{lines} lines before");
    }
}

/// The header row goes with the first row under it, though that row is taller than the rest
/// of the page: the two move to the next page together.
#[test]
fn a_header_row_goes_with_a_tall_first_row() {
    let tall = format!("start {}", "w ".repeat(40));
    for lines in 0..10 {
        let mut events = paragraphs(&[lines.max(1)][..usize::from(lines > 0)]);
        events.extend(table(&cells(&[&["Head", "Also"], &[&tall, "more"], &["body", "more"]]), true));
        let pages = paginate(events.clone(), table_config(), 0);
        assert_table_pages(&events, &pages);
        let shown = shown_words(&pages);
        let page_of = |word: &str| shown.iter().find(|(shown, _)| shown == word).map(|(_, page)| *page);
        assert_eq!(page_of("Head"), page_of("start"), "{lines} lines before");
    }
}

/// A row taller than a page goes on under the repeated header row, whose boxes keep their
/// bottom rule; the place of a word of a later cell shown on the first page stays there.
#[test]
fn a_row_cut_by_a_page_keeps_the_header_closed_and_its_places() {
    let long = "word ".repeat(60);
    let events = table(&cells(&[&["H1", "H2"], &[&long, "target"], &["b", "c"]]), true);
    let pages = paginate(events.clone(), table_config(), 0);
    assert!(pages.len() > 1);
    // On the second page: the header again, closed, then the rest of the row in open boxes.
    let second = &pages[1].cells;
    assert!(second[..2].iter().all(|cell| !cell.open_top && !cell.open_bottom), "{second:?}");
    assert!(second[2..4].iter().all(|cell| cell.open_top), "{second:?}");
    // "target" shows on the first page, and its place is there.
    let (content, _) = positions(&events);
    let target = content
        .iter()
        .find_map(|content| match content {
            Content::Word(word, pos) if word == "target" => Some(*pos),
            _ => None,
        })
        .unwrap();
    let shown = shown_words(&pages);
    let page = shown.iter().find(|(word, _)| word == "target").unwrap().1;
    let holding = pages.partition_point(|page| page.start <= target).saturating_sub(1);
    assert_eq!((page, holding), (0, 0));
    assert!(pages.windows(2).all(|pair| pair[0].start <= pair[1].start));
}

/// A cell spanning two columns and two rows: the two boxes under it go on it.
#[test]
fn boxes_under_a_cell_spanning_columns_and_rows_go_on_it() {
    let mut events = vec![Owned::TableStart, Owned::RowStart, Owned::CellStart(Cell::DATA.spanning(2, 2))];
    events.extend([Owned::Run("big".into(), InlineStyle::REGULAR), Owned::CellEnd]);
    events.extend([Owned::CellStart(Cell::DATA), Owned::Run("x".into(), InlineStyle::REGULAR), Owned::CellEnd]);
    events.extend([Owned::RowEnd, Owned::RowStart, Owned::CellStart(Cell::DATA)]);
    events.extend([Owned::Run("y".into(), InlineStyle::REGULAR), Owned::CellEnd, Owned::RowEnd, Owned::TableEnd]);
    let pages = paginate(events.clone(), table_config(), 0);
    assert_table_pages(&events, &pages);
    let boxes: Vec<(i16, bool, bool)> =
        pages[0].cells.iter().map(|cell| (cell.y, cell.open_top, cell.open_bottom)).collect();
    assert_eq!(boxes, [(0, false, true), (0, false, false), (25, true, false), (25, true, false), (25, false, false)]);
}

/// With hyphenation a column may be as narrow as the widest piece of its words: a table of
/// long words stays a table where without it it is a list.
#[test]
fn hyphenation_lets_columns_of_long_words_stay_columns() {
    let words = ["representation", "internationalization", "characteristically", "understanding", "communication"];
    let row: Vec<String> = words.iter().map(|word| word.to_string()).collect();
    let mut events = vec![Owned::Language("en")];
    events.extend(table(&[row.clone(), row], false));
    for (hyphenation, list) in [(false, true), (true, false)] {
        let pages = paginate(events.clone(), LayoutSettings { hyphenation, ..table_config() }, 0);
        // A list has a box as wide as the page for every cell.
        let boxes: Vec<u16> = pages.iter().flat_map(|page| page.cells.iter().map(|cell| cell.width)).collect();
        assert_eq!(boxes.len(), 10);
        assert_eq!(boxes.iter().all(|width| *width == 240), list, "hyphenation {hyphenation}: {boxes:?}");
    }
}

/// A cell of words each linked out of the book to an address of its own: the addresses kept
/// are bounded like the words, and every word shows once, with its link.
#[test]
fn the_addresses_of_links_in_a_table_are_bounded() {
    let mut events = vec![Owned::TableStart, Owned::RowStart, Owned::CellStart(Cell::DATA)];
    for word in 0..300 {
        events.push(Owned::LinkOut(format!("https://example.com/{word:04}/{}", "x".repeat(170)).leak()));
        events.push(Owned::Run(format!("w{word} "), InlineStyle::REGULAR));
        events.push(Owned::LinkEnd);
    }
    events.extend([Owned::CellEnd, Owned::RowEnd, Owned::TableEnd]);
    let pages = paginate(events.clone(), table_config(), 0);
    let mut shown: Vec<String> = shown_words(&pages).into_iter().map(|(word, _)| word).collect();
    let mut words = script_words(&events);
    shown.sort();
    words.sort();
    assert_eq!(shown, words);
    assert_eq!(pages.iter().map(|page| page.links.len()).sum::<usize>(), 300);
}

/// A word wider than its column is cut into pieces as wide as the column takes, which are not
/// cut again at the ends of lines.
#[test]
fn a_word_wider_than_its_column_is_cut_once() {
    let cell = "a representation of internationalization";
    let mut events = vec![Owned::Language("en")];
    events.extend(table(&[vec![cell.to_string(); 4]], false));
    let pages = paginate(events, LayoutSettings { hyphenation: true, viewport_width: 88, ..table_config() }, 0);
    // Cut again at a line end, "representation" was "a repre-", "sen-", "tation of".
    assert_eq!(
        framed_lines(&pages)[..6],
        ["5,3: a", "5,23: represen-", "5,43: tation of", "5,63: interna-", "5,83: tional-", "5,103: ization"]
    );
}

/// A word wider than its squeezed column, without hyphenation, is cut where the column ends: it
/// does not run into the next.
#[test]
fn a_word_without_breaks_is_cut_at_its_column() {
    let mut events = vec![Owned::Language("en")];
    events.extend(table(&[vec!["ab zzzzzzzzzzzzz".to_string(); 4]], false));
    let pages = paginate(events, table_config(), 0);
    let narrowest = pages[0].cells.iter().map(|cell| i32::from(cell.width)).min().unwrap_or(0);
    assert!(pages[0].cells.len() == 4 && narrowest < 13 * 8, "a grid of squeezed columns");
    let lines = framed_lines(&pages);
    assert!(lines.contains(&"5,23: zzzzzz".to_string()), "{lines:?}");
    for line in lines.iter().filter(|line| *line != "--") {
        let text = line.split(": ").nth(1).unwrap_or("");
        assert!(8 * text.chars().count() as i32 <= narrowest, "{line} in {narrowest}");
    }
}

/// A table of `rows` rows of two cells under a header row.
fn long_table(rows: usize) -> Vec<Owned> {
    let mut all = vec![vec!["Name".to_string(), "Value".to_string()]];
    all.extend((0..rows).map(|row| vec![format!("n{row}"), format!("v{row}")]));
    table(&all, true)
}

#[test]
fn the_header_row_is_drawn_again_on_every_page_a_table_goes_on_to() {
    let events = long_table(20);
    let pages = paginate(events.clone(), table_config(), 0);
    assert!(pages.len() >= 3);
    assert_table_pages(&events, &pages);
    assert!(pages[0].repeats.is_empty(), "the header row of the first page is the table's own");
    for page in &pages[1..] {
        assert_eq!(page.repeats, [0, 1], "the header again");
        let PageElement::Line { line, .. } = &page.elements[0] else { panic!("a line") };
        assert_eq!(line.words[0].text, b"Name");
        assert!(page.notes.is_empty() && page.links.is_empty());
    }
    // A header taller than a third of the page is not repeated.
    let tall = LayoutSettings { viewport_height: 60, ..table_config() };
    let pages = paginate(events.clone(), tall, 0);
    assert!(pages.iter().all(|page| page.repeats.is_empty()));
    assert_table_pages(&events, &pages);
    for batch in [1, 3] {
        assert_eq!(paginate(events.clone(), table_config(), batch), paginate(events.clone(), table_config(), 0));
    }
}

#[test]
fn a_table_too_wide_for_the_page_is_a_list_under_the_words_of_its_header() {
    let header: Vec<String> = (0..8).map(|column| format!("Header{column}")).collect();
    let row: Vec<String> = (0..8).map(|column| format!("value{column}")).collect();
    let mut events = table(&[header, row.clone(), row], true);
    events.extend(paragraph("after"));
    let pages = paginate(events.clone(), table_config(), 0);
    // The header row shows as the labels of the first row, once, then as repeated labels.
    let mut shown: Vec<String> = shown_words(&pages).into_iter().map(|(word, _)| word).collect();
    let mut words = script_words(&events);
    shown.sort();
    words.sort();
    assert_eq!(shown, words);
    assert!(pages.windows(2).all(|pair| pair[0].start <= pair[1].start));
    let lines = framed_lines(&pages);
    assert_eq!(lines[..4], ["5,3: Header0", "70,3: value0", "5,28: Header1", "70,28: value1"]);
    assert_eq!(lines[17..19], ["*5,35: Header0", "70,35: value0"]);
    let labels = pages.iter().map(|page| page.repeats.len()).sum::<usize>();
    assert_eq!(labels, 8, "a label repeated for every cell of the second row");
    for batch in [1, 2] {
        assert_eq!(paginate(events.clone(), table_config(), batch), pages);
    }
}

#[test]
fn a_row_taller_than_a_page_is_cut_between_lines() {
    let long = "word ".repeat(60);
    let events = table(&cells(&[&["a", &long], &["b", "c"]]), false);
    let pages = paginate(events.clone(), table_config(), 0);
    assert!(pages.len() >= 2);
    let shown: Vec<String> = shown_words(&pages).into_iter().map(|(word, _)| word).collect();
    let mut expected = script_words(&events);
    expected.sort();
    let mut sorted = shown.clone();
    sorted.sort();
    assert_eq!(sorted, expected, "every word once");
    // The second page goes on in boxes without their top rule.
    assert!(pages[1].cells.iter().take(2).all(|cell| cell.open_top));
    assert!(pages[0].cells.iter().all(|cell| cell.y + cell.height as i16 <= 200));
    for batch in [1, 2] {
        assert_eq!(paginate(events.clone(), table_config(), batch), pages);
    }
}

#[test]
fn a_table_past_the_bounds_goes_on_by_the_columns_of_its_first_rows() {
    let rows = MAX_TABLE_WORDS; // two words a row: the bounds are passed halfway
    let events = long_table(rows);
    let pages = paginate(events.clone(), table_config(), 0);
    assert_table_pages(&events, &pages);
    let widths: Vec<u16> = pages.iter().flat_map(|page| page.cells.iter().map(|cell| cell.width)).collect();
    assert!(widths.chunks(2).all(|pair| pair == &widths[..2]), "the same columns throughout");
    for batch in [1, 7] {
        assert_eq!(paginate(events.clone(), table_config(), batch), pages);
    }
    // A row longer than the bounds alone is cut, and goes on in a box without its top rule.
    let long: Vec<String> = (0..MAX_TABLE_WORDS + 40).map(|word| format!("w{word}")).collect();
    let events =
        table(&[vec!["x".into(), "y".into()], vec!["z".into(), long.join(" ")], vec!["u".into(), "v".into()]], false);
    let pages = paginate(events.clone(), table_config(), 0);
    assert_table_pages(&events, &pages);
    assert!(pages.iter().any(|page| page.cells.iter().any(|cell| cell.open_top)));
    assert_eq!(paginate(events.clone(), table_config(), 1), pages);
    // A first row past the bounds: paragraphs.
    let events = table(&[vec![long.join(" "), "next".into()], vec!["a".into(), "b".into()]], false);
    let pages = paginate(events.clone(), table_config(), 0);
    assert_table_pages(&events, &pages);
    assert!(pages.iter().all(|page| page.cells.is_empty()));
    assert_eq!(paginate(events.clone(), table_config(), 1), pages);
}

#[test]
fn notes_links_and_anchors_in_cells_go_to_their_pages() {
    let mut events = vec![Owned::Anchor("t"), Owned::TableStart, Owned::RowStart, Owned::CellStart(Cell::DATA)];
    events.extend([
        Owned::Run("see".into(), InlineStyle::REGULAR),
        Owned::NoteRef(0, "n1"),
        Owned::CellEnd,
        Owned::CellStart(Cell::DATA),
        Owned::LinkTo(0, "x"),
        Owned::Run("go there".into(), InlineStyle::REGULAR),
        Owned::LinkEnd,
        Owned::LineBreak,
        Owned::Run("now".into(), InlineStyle::REGULAR),
        Owned::CellEnd,
        Owned::RowEnd,
        Owned::TableEnd,
    ]);
    let mut parser = Paginated::new(Script::new(events.clone()), table_config());
    let mut pages = Vec::new();
    assert!(parser.parse_pages(&Monospace, &mut |page| pages.push(page), 0, &mut || false));
    assert_eq!(pages[0].notes, [PageNote { line: 0, word: 0, note: NoteId::new(0, "n1") }]);
    let target = LinkTarget::Internal(NoteId::new(0, "x"));
    assert_eq!(pages[0].links, [PageLink { line: 1, first: 0, last: 1, target }]);
    assert_eq!(parser.paginator().anchor_page(0, "t"), Some(0));
    assert_eq!(framed_lines(&pages), ["5,3: see", "38,3: go there", "38,23: now", "--"]);
}

#[test]
fn without_tables_each_cell_is_a_paragraph() {
    let mut events = paragraph("before");
    events.extend(table(&cells(&[&["a b", "c"], &["d", "e"]]), true));
    let config = LayoutSettings { typesetting: Typesetting::VERSION_5, ..table_config() };
    let pages = paginate(events.clone(), config, 0);
    assert_starts(&events, &pages);
    assert!(pages[0].cells.is_empty());
    assert_eq!(lines(&pages), ["0: before", "40: a b", "80: c", "120: d", "160: e", "--"]);
}

#[test]
fn a_heading_before_a_table_goes_to_the_next_page_with_its_first_row() {
    let mut events = paragraph(&"text ".repeat(40));
    events.extend(heading("Table"));
    events.extend(table(&cells(&[&["a", "b"], &["c", "d"]]), false));
    let pages = paginate(events.clone(), table_config(), 0);
    assert_table_pages(&events, &pages);
    let first = &pages[1].elements[0];
    let PageElement::Line { line, .. } = first else { panic!("a line") };
    assert_eq!(line.words[0].text, b"Table");
    let off = LayoutSettings {
        typesetting: Typesetting { keep_with_next: false, ..Typesetting::VERSION_6 },
        ..table_config()
    };
    let pages = paginate(events.clone(), off, 0);
    let PageElement::Line { line, .. } = &pages[1].elements[0] else { panic!("a line") };
    assert_eq!(line.words[0].text, b"a");
}

#[test]
fn table_events_outside_a_table_and_pictures_inside_one_do_no_harm() {
    let mut events =
        vec![Owned::RowStart, Owned::CellStart(Cell::DATA), Owned::Run("loose".into(), InlineStyle::REGULAR)];
    events.extend([Owned::CellEnd, Owned::RowEnd, Owned::TableEnd, Owned::TableStart, Owned::TableStart]);
    events.extend([Owned::Run("stray".into(), InlineStyle::REGULAR), picture(1, 20, 20)]);
    events.extend([Owned::CellStart(Cell::DATA), Owned::Run("after".into(), InlineStyle::REGULAR), Owned::TableEnd]);
    // Words after a table with no block of their own (a flat HTML block) are laid out.
    events.push(Owned::Run("tail".into(), InlineStyle::REGULAR));
    let pages = paginate(events.clone(), table_config(), 0);
    let shown: Vec<String> = shown_words(&pages).into_iter().map(|(word, _)| word).collect();
    assert_eq!(shown, ["loose", "stray", "after", "tail"]);
    assert!(pages.iter().any(|page| page.elements.iter().any(|element| matches!(element, PageElement::Image { .. }))));
}

/// A pattern file of the tag `pl` without patterns but the exception `abcdefgh` (`abc-de-fgh`),
/// with the letters `a` to `z` (format version 1 of paperust-hyphen).
fn pattern_file() -> std::sync::Arc<paperust_hyphen::PatternFile> {
    use paperust_hyphen::file::{HEADER_LEN, MAGIC, VERSION, checksum};
    let letters: Vec<u8> =
        ('a'..='z').flat_map(|c| [u32::from(c).to_le_bytes(), u32::from(c).to_le_bytes()]).flatten().collect();
    let trie = [0u8, 0, 0, 0, 0];
    let mut exceptions = 4u32.to_le_bytes().to_vec();
    exceptions.extend_from_slice(&[8]);
    exceptions.extend_from_slice(b"abcdefgh");
    exceptions.extend_from_slice(&[2, 3, 5]);
    let trie_at = HEADER_LEN + letters.len();
    let exceptions_at = trie_at + trie.len();
    let len = exceptions_at + exceptions.len();
    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(&[VERSION, 2, 2, 0]);
    bytes.extend_from_slice(b"pl\0\0\0\0\0\0");
    for value in [len, 0, HEADER_LEN, letters.len(), trie_at, trie.len(), exceptions_at, exceptions.len(), 1, 0] {
        bytes.extend_from_slice(&(value as u32).to_le_bytes());
    }
    bytes.extend_from_slice(&letters);
    bytes.extend_from_slice(&trie);
    bytes.extend_from_slice(&exceptions);
    let sum = checksum(&bytes[HEADER_LEN..]);
    bytes[20..24].copy_from_slice(&sum.to_le_bytes());
    std::sync::Arc::new(paperust_hyphen::PatternFile::parse(bytes).unwrap())
}

#[test]
fn languages_that_are_not_built_in_take_their_pattern_file() {
    use std::cell::RefCell;
    use std::rc::Rc;
    // 12 letters and a space leave room for `abcde` and its hyphen, not for `abcdefgh`.
    let book = |language| {
        let mut events = vec![Owned::Language(language)];
        events.extend(paragraph("xxxxxxxxxxxx abcdefgh"));
        events
    };
    let lay_out = |language, hyphenation| {
        let asked = Rc::new(RefCell::new(Vec::new()));
        let found = Rc::clone(&asked);
        let mut parser = Paginated::new(Script::new(book(language)), LayoutSettings { hyphenation, ..config() })
            .with_pattern_files(move |tag| {
                found.borrow_mut().push(tag.to_string());
                (tag == "pl-PL").then(pattern_file)
            });
        let mut pages = Vec::new();
        while parser.has_more_content() {
            assert!(parser.parse_pages(&Monospace, &mut |page| pages.push(page), 10, &mut || false));
        }
        let asked = asked.borrow().clone();
        (lines(&pages), asked)
    };
    let (with_file, asked) = lay_out("pl-PL", true);
    assert_eq!(asked, ["pl-PL"], "asked once, with the tag of the event");
    assert_eq!(with_file[0], "0: xxxxxxxxxxxx abcde-", "broken at the exception");
    let (without_file, asked) = lay_out("cs", true);
    assert_eq!(asked, ["cs"]);
    assert_eq!(without_file[0], "0: xxxxxxxxxxxx", "no file, no patterns");
    // A built-in language and hyphenation off ask for no file.
    assert_eq!(lay_out("en", true).1, Vec::<String>::new());
    let (off, asked) = lay_out("pl-PL", false);
    assert!(asked.is_empty());
    assert_eq!(off, without_file);
}
