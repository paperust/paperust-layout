//! The paginator on scripted event sources and a monospace measure.

use std::io;

use paperust_doc::{
    Align, Block, Direction, Event, EventSource, InlineStyle, Located, MAX_RUN_BYTES, Progress, Role, SourcePos,
};
use paperust_fonts::Style;
use paperust_layout::{
    BlockStyle, ContentParser, LongBlocks, MAX_SECTIONS, Page, PageElement, Paginated, RenderConfig, Section,
    TextMeasure,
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
}

/// An event that owns its text.
#[derive(Debug, Clone)]
enum Owned {
    Language(&'static str),
    Direction(Direction),
    BlockStart(Block),
    Run(String, InlineStyle),
    LineBreak,
    SoftBreak,
    Chapter(String),
    PageBreak,
    BlockEnd,
}

/// A source that plays a list of events, counts its pauses and can fail once.
struct Script {
    events: Vec<Owned>,
    next: usize,
    pauses: u32,
    fail_at: Option<usize>,
}

impl Script {
    fn new(events: Vec<Owned>) -> Self {
        Self { events, next: 0, pauses: 0, fail_at: None }
    }
}

impl EventSource for Script {
    fn next_event(&mut self) -> io::Result<Option<Located<'_>>> {
        if self.fail_at == Some(self.next) {
            self.fail_at = None;
            return Err(io::Error::other("a read error"));
        }
        let Some(owned) = self.events.get(self.next) else { return Ok(None) };
        let pos = SourcePos::new(0, self.next as u32);
        self.next += 1;
        let event = match owned {
            Owned::Language(tag) => Event::Language(tag),
            Owned::Direction(direction) => Event::Direction(*direction),
            Owned::BlockStart(block) => Event::BlockStart(*block),
            Owned::Run(text, style) => Event::Run { text: text.as_bytes(), style: *style, glue: false },
            Owned::LineBreak => Event::LineBreak,
            Owned::SoftBreak => Event::SoftBreak,
            Owned::Chapter(title) => Event::Chapter(title),
            Owned::PageBreak => Event::PageBreak,
            Owned::BlockEnd => Event::BlockEnd,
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

fn config() -> RenderConfig {
    RenderConfig {
        font_id: 0,
        line_compression: 1.0,
        indent_level: 0,
        spacing_level: 3,
        paragraph_alignment: BlockStyle::Justified,
        hyphenation: true,
        show_images: false,
        viewport_width: 160,
        viewport_height: 100,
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
fn paginate(events: Vec<Owned>, config: RenderConfig, batch: u32) -> Vec<Page> {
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
        events.push(Owned::BlockStart(Block { role: Role::Heading(1), align: Align::Center }));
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
        Owned::BlockStart(Block { role: Role::Heading(2), align: Align::Center }),
        Owned::Run("Title".into(), InlineStyle::BOLD_ITALIC),
        Owned::BlockEnd,
        Owned::BlockStart(Block::PARAGRAPH),
        Owned::Run("plain".into(), InlineStyle::REGULAR),
        Owned::Run("bold".into(), InlineStyle::BOLD),
        Owned::BlockEnd,
        Owned::BlockStart(Block { role: Role::Quote, align: Align::Right }),
        Owned::Run("right".into(), InlineStyle::ITALIC),
        Owned::BlockEnd,
    ];
    let pages = paginate(events, RenderConfig { paragraph_alignment: BlockStyle::Left, ..config() }, 0);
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
        Owned::BlockStart(Block { role: Role::Paragraph, align: Align::Left }),
        Owned::Run("later".into(), InlineStyle::REGULAR),
        Owned::BlockEnd,
    ];
    let pages = paginate(events, config(), 0);
    let lines: Vec<_> = pages[0].lines().map(|(line, ..)| line.clone()).collect();
    // Right-to-left words run from the right edge; a left-aligned block flips to the right.
    assert_eq!(lines[0].words[0].x, 160 - 6 * 8);
    assert_eq!(lines[1].style, BlockStyle::Right);
}

#[test]
fn the_language_hyphenates_only_with_hyphenation_on() {
    let text = "ab consectetur consectetur consectetur consectetur";
    let with = |language: bool, hyphenation: bool| {
        let mut events = if language { vec![Owned::Language("en")] } else { Vec::new() };
        events.extend(paragraph(text));
        lines(&paginate(events, RenderConfig { viewport_width: 104, hyphenation, ..config() }, 0))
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
    let pages = paginate(paragraph(&"word ".repeat(1100)), RenderConfig { indent_level: 2, ..config() }, 0);
    let indented = pages
        .iter()
        .flat_map(Page::lines)
        .filter(|(line, ..)| line.words.first().is_some_and(|word| word.text.starts_with("\u{2003}".as_bytes())))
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
fn paginate_long(events: Vec<Owned>, rule: LongBlocks, config: RenderConfig, batch: u32) -> (Vec<Page>, Vec<Section>) {
    let mut parser = Paginated::new(Script::new(events), config).with_long_blocks(rule);
    let mut pages = Vec::new();
    while parser.has_more_content() {
        assert!(parser.parse_pages(&Monospace, &mut |page| pages.push(page), batch, &mut || false));
    }
    let sections = parser.sections().to_vec();
    (pages, sections)
}

fn indented_lines(pages: &[Page]) -> usize {
    pages
        .iter()
        .flat_map(Page::lines)
        .filter(|(line, ..)| line.words.first().is_some_and(|word| word.text.starts_with("\u{2003}".as_bytes())))
        .count()
}

#[test]
fn a_long_block_keeps_its_last_line_at_soft_breaks_and_is_not_cut() {
    let config = RenderConfig { indent_level: 2, ..config() };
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
    // The source indices go on through the whole block.
    let last = whole.iter().flat_map(Page::lines).last().map(|(line, ..)| line.source_last);
    assert_eq!(last, Some(1299));
    // Plain text's rule cuts the block into pieces of 512 words, each indented, and ignores
    // the soft breaks.
    let (cut, _) = paginate_long(lined_paragraph(130), LongBlocks::Cut, config.clone(), 0);
    assert_eq!(indented_lines(&cut), 3);
    let without_breaks: Vec<Owned> =
        lined_paragraph(130).into_iter().filter(|event| !matches!(event, Owned::SoftBreak)).collect();
    assert_eq!(paginate_long(without_breaks, LongBlocks::Cut, config, 0).0, cut);
}

#[test]
fn a_long_block_takes_every_word_until_a_soft_break() {
    // 700 words in one source line: laid out in windows of 512 words only at the soft break.
    let mut events = vec![Owned::BlockStart(Block::PARAGRAPH)];
    events.extend(runs(&"word ".repeat(700), InlineStyle::REGULAR));
    events.extend([Owned::SoftBreak, Owned::Run("end".into(), InlineStyle::REGULAR), Owned::BlockEnd]);
    let (whole, _) = paginate_long(events.clone(), LongBlocks::KeepLastLine, config(), 0);
    assert_eq!(paginate_long(events, LongBlocks::KeepLastLine, config(), 1).0, whole);
    let all: Vec<_> = whole.iter().flat_map(Page::lines).collect();
    // The first window of 512 words ends its line; the last line holds the word after the break.
    let first_window_end = all.iter().position(|(line, ..)| line.source_last == 511).unwrap();
    assert_eq!(all[first_window_end + 1].0.source_first, 512);
    assert_eq!(all.last().map(|(line, ..)| line.source_last), Some(700));
}

#[test]
fn chapters_get_the_page_of_the_first_line_of_their_block() {
    let heading = Block { role: Role::Heading(1), align: Align::Center };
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
