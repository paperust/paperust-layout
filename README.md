# paperust-layout

Line breaking, justification, pagination of document events, and the `ContentParser` trait.

The text layout of [Paperust](https://github.com/paperust/paperust), an independent project for
[Xteink](https://www.xteink.com) e-paper readers. It turns the words of a paragraph into
positioned lines and stacks the lines into pages, in bounded memory, and defines the interface
every book format implements. The parsers of [paperust-formats](https://github.com/paperust/paperust-formats) emit
the events of [paperust-doc](https://github.com/paperust/paperust-doc), and
[paperust-app](https://github.com/paperust/paperust/tree/main/crates/paperust-app) feeds them to
the `Paginator` with the reader's settings and keeps the pages of a book on the SD card (its
own page cache).

## Features

- `ParsedText`: greedy line filling of one block (a paragraph or a heading) with hyphenation,
  justification (`BlockStyle::Justified`, `Left`, `Center`, `Right`; a justified line spreads
  the pixels left over among its gaps, so it ends at the right edge), a first-line indent before
  the first word (`TextMeasure::indent_width`; on the right of a right-to-left line) and
  right-to-left lines. A word split at a line end has a `hyphen_after` flag, and each line is
  handed out with a `LineInfo` that says whether it is the first and the last of its block. Attaching punctuation stays with the previous word, a line may break
  between any two CJK characters, soft hyphens are break points, and with hyphenation on, words
  wider than the line are split before layout. Lines are taken off the front as they are
  emitted, so an interrupted layout keeps exactly the words that are not on a page yet.
- `LayoutContext` brings the measure, the `Hyphenator` of
  [paperust-hyphen](https://github.com/paperust/paperust-hyphen) and the viewport width.
- `TextMeasure` is the font metrics trait; `FontMeasure` implements it over a `FontFamily` of
  [paperust-fonts](https://github.com/paperust/paperust-fonts) with the `Shaper` the renderer
  draws with (`FontMeasure::with_shaper`; the shaper of `Typesetting::CURRENT` with `new`, the
  shaping of version 3 with a `Spacing` with `with_spacing`), so the two cannot drift; over the
  families of the sizes of a font (`with_sizes`, up to `MAX_SIZES`, the body text in one of
  them) it measures each size step with its family (`at_step`) and finds the step nearest to a
  size in percent by the ratio of the line heights (`size_step`); a font of one size has step 0
  only, and every size is drawn at it.
- Sizes (the typographic scale): a word has a `Face` (style, size step, small capitals) and a
  `LineWord` its `size` step. A block is laid out at the size of its `Block::size` (percent of
  the body text, a style sheet's `font-size`), else at that of its heading level
  (`HEADING_SIZES`, with `Typesetting::heading_sizes`), else at the body size; a run at its
  `InlineStyle::size` in percent of its block's. Its spaces and indent are of its size, each
  line is as tall as the line height of its largest size (and of its block's), times the line
  height of a `Block::line_height` (`line_height_scale`: in percent of the font size as CSS
  gives it, against `normal` at 1.2, never closer than the font's nor more than twice as far).
  A word in small capitals (`InlineStyle::small_caps`) is drawn as runs of capitals and of
  lowercase letters made capitals at the size of `SMALL_CAPS_PERCENT` (the next smaller step),
  each a `LineWord` of the line.
- `Page`, `PageElement` (a `Line` of `LineWord`s, or an `Image` with the path of a converted
  BMP), `TextLine`. A page has its `start`: the position in the source (`SourcePos` of
  paperust-doc) of its first word or picture. Every word has the position of its run plus its
  offset in the run's text, never before the word before it (a CJK character split out of a word
  its own, the pieces of a hyphenated or split word the word's; a picture is never before the
  word before it either), so it does not depend on the settings; the starts of the pages never
  go back. The page that holds a position in any layout is the last one that starts at or before
  it (the last of pages with equal starts): a place saved as the start of a page is found again
  after the font, the margins or the screen change.
- `Paginator`: the one page filler of the document events of
  [paperust-doc](https://github.com/paperust/paperust-doc). It pulls events from an `EventSource`
  and lays them out: a `ParsedText` per block (alignment from the event or the reader's setting,
  the first-line indent from the block's `indent` in pixels or else the setting, inline styles to font styles, the language's hyphenation patterns when
  `LayoutSettings::hyphenation` is on (the built-in ones, else the pattern file that the caller's
  `with_pattern_files` finds for the tag of the `Language` event, else none), the direction of a `Direction` event on: `Ltr`, `Rtl`, or `Auto`, each paragraph's own), the paragraph
  spacing after a block with words, line breaks, empty lines, page breaks (also a block's
  `break_before`, which starts a page unless the page is empty), chapters (`sections`: a
  `Chapter` event gets the page of its block's first line, a `ChapterStart` the page it starts
  on, named by the words between `TitleStart` and `TitleEnd`), pictures (placed as the C++
  firmware places them in EPUB chapters, their file named by `with_image_names` from the handle
  the image sink of the source gave them), widow and orphan control (a line or two go to the
  next page so that no page ends with the first line of a block alone or starts with its last
  line alone), headings (`Role::Heading`) kept with the block after them, four lines at most,
  with chapters and anchors going along with their lines, and a page limit per batch after
  which it continues exactly where it stopped. The work of an event is a short queue of steps, so it never
  keeps borrowed event text and the batch size does not change the pages. A failing source stops
  the batch, and `last_error` keeps its error until the next one (a source stopped by
  `should_abort` leaves none). Where the formats differ, the
  paginator has an option, so that each keeps its pages: `LongBlocks` says how a block of more
  than 512 words is laid out (`Cut`, plain text: in pieces that indent again; `KeepLastLine`,
  Markdown: by its complete lines at each `SoftBreak`, the last line waiting for more words;
  `MovingMark`, FB2: by its complete lines whenever it reaches a mark that moves on after each
  layout; `MarkAtSoftBreak`, HTML: by its complete lines at the first `SoftBreak` past a mark).
  `with_html_blocks` adds the rules of HTML and EPUB: a block's `Insets` (the top once, the lines
  between the side insets, the bottom, as `SpaceBelow` sets it, before the paragraph spacing), a
  `BlockStart` before any word restyles the open block, a picture ends the lines before it, each
  file of the book (the `spine` of the positions) is a part that ends with a page of its own,
  `Anchor` events bound to the page of the first line or picture after them
  (`anchor_page(spine, id)`, `part_start(spine)`, `parts_done`), and a block whose line breaking
  passes the page limit is broken to its end, its extra lines waiting for the next batch, so the
  batch size does not change the pages here either. Notes: a `NoteRef` marks the last word of
  the open block, which its page keeps as a `PageNote` (`Page::notes`, one list per page: the
  index of the line, of the word, of a word split by hyphenation its last piece, and the
  `NoteId`; it moves with a line carried to the next page), and the events between
  `NoteStart` and `NoteEnd` (a note body) are left out of the flow; `with_note_index` keeps each
  note found with the position of its body for `take_notes`, a batch ending once
  `MAX_NOTES_PER_BATCH` (64) wait. The events of one note (`NoteEvents` of paperust-doc) are laid
  out alone as any document. Links: the words between `LinkStart` and `LinkEnd` (also over the
  blocks they span) are kept by their page as `PageLink`s (`Page::links`: per line the index of
  the line, of the first and last word of the run of one link, and its `LinkTarget`, an id of a
  file, the start of a file, or a URL out of the book); a word cut by two links is in the second,
  a link without words is none, a `NoteRef` inside a link (a raised mark) makes it none, and
  `Target`s place nothing. Links and notes change no line. Tables (`TableStart` to `TableEnd`,
  with `Typesetting::tables`): the cells are kept until the table ends and measured (the widest
  word, or with hyphenation the widest piece of a word between its break points, and the
  paragraphs on one line); the columns take their widest widths if they fit the page, else their
  narrowest and a share of the rest, else their narrowest squeezed by up to three quarters (a
  word wider than its column is cut once into pieces as wide as it takes, at its break points
  with hyphenation, else, or when none fits, at the last letter that fits); a table that still
  does not fit is laid out as a list, each cell beside the words of its
  column's header (repeated lines, `Page::repeats`; one header row over every cell of the first
  row shows as its labels instead of a box of its own). A row is as tall as its tallest cell and
  goes to the next page whole unless it is taller than a page (then it is cut between lines, and
  the next page starts after the last word of this one); a cell spanning rows has its words in
  its first row; each cell gets a box (`Page::cells`, `PageCell`: drawn as a thin frame, without
  its top rule where it goes on a box above and without its bottom rule where a box of the next
  row of the same page goes on it, never a header box); the header rows (the first rows of
  header cells, at most three, within a third of the page) go on a page only with the first row
  under them and come again at the top of every page the table goes on to; a heading before a
  table goes with its first row. The cells kept are bounded (`MAX_TABLE_WORDS`,
  `MAX_TABLE_TEXT`, `MAX_TABLE_CELLS`, `MAX_TABLE_COLUMNS`, and 4 KiB of the addresses of links):
  past them the rows kept are laid out and the rest of the table follows by their columns (the
  rest of a row cut there in boxes on its first part), and a first row past them makes the
  table paragraphs, one a cell (as with `tables` off); words of another file end a table. `Paginated` pairs a source with it as a
  `ContentParser`. Every format goes through it; the formats themselves are read by the
  `TextSource`, `MarkdownSource`, `Fb2Source` and `HtmlSource` of paperust-formats.
- `ContentParser`: the trait of a book parser, resumable in batches: `parse_pages` with a page
  limit and a `should_abort` callback, `has_more_content`, `progress` and `sections`
  (`Section`: the first page and title of a chapter).
- `LayoutSettings`: the reader's settings the paginator lays out by (line compression, indent,
  paragraph spacing, alignment, hyphenation, viewport, typesetting); the font is the measure of
  each batch. `LAYOUT_VERSION` (6) changes whenever the crate lays the same words out
  differently or gives the pages other starts, so that a page cache keyed on it (the reader's
  `RenderConfig::cache_key` in paperust-app) does not reuse pages of an older layout.
  `Typesetting` has a switch per rule of version 3 (`hyphen_flag`, `spread_leftover`,
  `indent_box`, `widows_orphans`, `keep_with_next`) and of version 4: `fractional_advances` and
  `kerning` (the glyphs of a word spaced by the font's advances in sixteenths of a pixel and its
  kerning pairs), `advance_widths` (a word as wide as its advance rather than its ink), `bidi`
  (the paragraph level from a `Direction` of `Ltr` or `Rtl`, else the first strong character, the words
  resolved into levels by UAX #9 of paperust-text with the words around them, a word of two
  directions drawn in pieces of one (`LineWord::rtl`), each line reordered) and `cjk_breaks`
  (CJK words broken at the opportunities of UAX #14 with kinsoku, their pieces glued, the gap
  between two pieces at the lower of their levels), and of version 5 `heading_sizes` (headings
  of levels 1 and 2 up to two and one sizes up, limited by the largest size of the font; version
  5 also lays out the sizes, line heights, small capitals and raised or lowered runs that the
  source gives, which its parser can turn off) and `joined_runs` (a run with `glue` goes on the
  word before it, with no space and no line break between them), and of version 6 `tables`
  (tables as rows of cells; off, each cell is a paragraph);
  `Typesetting::shaper` gives the measure and the renderer the same `TextShaper`. `CURRENT`
  (`VERSION_6`) turns every rule on, `VERSION_5`, `VERSION_4` and `VERSION_3` give the pages of
  those versions, and a test can turn one rule off.

## Limits and security

- A block longer than `MAX_WORDS_PER_BLOCK` (512) words is laid out in windows of that size, so
  working memory stays bounded for a "paragraph" of any length.
- The `Paginator` holds the page being filled, one block of at most `MAX_WORDS_PER_BLOCK` words
  (with `LongBlocks::KeepLastLine`, up to that many plus the words of one line of the source,
  which the source bounds: Markdown reads lines of at most 64 KiB; with `MovingMark`, that many
  plus the words of one laid-out line), one picture waiting for its page, one copy of a run (at most
  `MAX_RUN_BYTES` of paperust-doc, 256 bytes; debug builds assert it) with the place of its next
  word (freed between batches once its words are in the block), a queue of at most 8 steps held
  in place, and the chapters found (`MAX_SECTIONS`). With `with_html_blocks` it holds also the
  lines past the page limit of one block (its mark plus one text piece of at most one window of
  `MAX_WORDS_PER_BLOCK` words), the first page of each file of the book, the anchors bound so far
  (a 64-bit hash of each id with its page; the source sends only the ids something refers to)
  and at most 32 anchors waiting for their page. A table being read keeps at most
  `MAX_TABLE_WORDS` (512) words of `MAX_TABLE_TEXT` (6 KiB) in `MAX_TABLE_CELLS` (256) cells
  and `MAX_TABLE_COLUMNS` (64) columns, with their marks, in buffers reserved once while it is
  read (23 KiB: 768 marks of 16 bytes, the text, 256 cells of 20 bytes), and the targets of its
  links and notes (at most one a word, with 4 KiB of addresses), and its header rows laid out
  once to repeat them. A word in the block keeps its position in 6
  bytes of padding it had anyway: the block takes no more memory. A reference to a note is a
  bit of the word and 24 bytes in its block until its line is laid out, and 16 on its page (a
  page without references pays nothing more); a word in a link is two bits of the word, its link
  one entry in its block until its last line is laid out (24 bytes, and the URL of an external
  one), and 32 bytes per line on its page; a line waiting for its page (`LineInfo`) holds its
  references and links behind one pointer (`LineMarks`), 8 bytes more than before notes;
  with `with_note_index`, at most `MAX_NOTES_PER_BATCH` notes wait for the caller.
- `MAX_SECTIONS` (1000) chapters are kept per book and `MAX_SECTION_TITLE_BYTES` (120) bytes per
  title; `Section::push_title_word` and the sources enforce the second, the `Paginator` and the
  format parsers the first.
- No `unsafe` code (`unsafe_code = "forbid"` in `[workspace.lints.rust]`), and no `unwrap`,
  `expect` or `panic!` outside tests.
- The crate has no fuzz targets of its own; the `book_*` targets of paperust-app
  (`crates/paperust-app/fuzz`) and its tests of the hostile books of paperust-formats
  (`tests/hostile.rs`) run the `Paginator` and the line breaking on hostile input.

## Usage

```rust
use paperust_doc::SourcePos;
use paperust_fonts::Style;
use paperust_hyphen::Hyphenator;
use paperust_layout::{BlockStyle, LayoutContext, ParsedText, TextMeasure};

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

    /// An en space a character wide, an em space two.
    fn indent_width(&self, level: u8) -> i32 {
        8 * i32::from(level.min(3))
    }
}

fn main() {
    let hyphenator = Hyphenator::for_language("en");
    let context = LayoutContext { measure: &Monospace, hyphenator: &hyphenator, viewport_width: 200 };

    // Justified, normal indent, hyphenation on, left to right.
    let mut block = ParsedText::new(BlockStyle::Justified, 2, true, false);
    // Each word at its byte in the source.
    let text = "Lorem ipsum dolor sit amet, consectetur adipiscing elit.";
    let mut byte = 0;
    for word in text.split(' ') {
        block.add_word(word.as_bytes().to_vec(), Style::Regular, SourcePos::new(0, byte));
        byte += word.len() as u32 + 1;
    }

    // Each line with the positions of its first and last word.
    let mut lines = Vec::new();
    let finished = block.layout_and_extract_lines(
        &context,
        &mut |line, info| lines.push((line, info.words)),
        true,
        &mut || false,
    );
    assert!(finished && block.is_empty());
    for (line, span) in &lines {
        let words: Vec<_> = line.words.iter().map(|word| String::from_utf8_lossy(&word.text)).collect();
        println!("{} (bytes {} to {})", words.join(" "), span.start().byte, span.end().byte);
    }
}
```

A book is paginated through a `ContentParser`, for example `Paginated::new(source, settings)` over
an `EventSource` of paperust-doc: call `parse_pages(&measure, &mut on_page, 5, &mut should_abort)`
while `has_more_content()` is true. The pages do not depend on the batch size. The paginator
polls `should_abort` during the line breaking, once per 1024 events and once per 20 soft breaks
(lines of the source).

## Building and testing

All tools come from the Nix dev shell (`flake.nix`).

```sh
nix develop -c just check   # cargo fmt --check, clippy -D warnings, tests
nix develop -c just test    # tests only
```

The other Paperust libraries are git dependencies on `github.com/paperust/*`. To build this
crate, check out every library repository next to this one (Cargo loads every patch, so all of
them must be present) and run `nix develop -c just siblings` once in the
[paperust](https://github.com/paperust/paperust) checkout. It installs the shared Cargo
configuration as `.cargo/config.toml` in the parent directory, which patches the git
dependencies to the sibling checkouts and sets the test-data directories that tests read from
other repositories. See [Development setup](https://github.com/paperust/paperust#development-setup)
and [Library repositories](https://paperust-site.paperust.workers.dev/developers/building/#library-repositories).

The tests read only the data of this repository; none of the `PAPERUST_*_DIR` variables is used.

CI (`.github/workflows/check.yaml`) checks out every library repository and the `tools/siblings`
folder of the firmware repository next to this one, with `SIBLINGS_TOKEN`, installs the shared
configuration and runs `nix develop -c just check`.

## Test data

This repository has no snapshots of its own. Its only test data is `testdata/fonts`:
the small reader face of the Paperust firmware (Roboto, 2 bits per pixel) in regular, bold and
italic, copied from
[paperust-builtin-fonts](https://github.com/paperust/paperust/tree/main/crates/paperust-builtin-fonts),
which the tests measure with.

The page snapshots of whole books, plain text included, live in paperust-app
(`crates/paperust-app/testdata/pages`), which pairs the formats with the paginator. The unit
tests in `src/` cover the shaped measure and line breaking.
`tests/paginator.rs` lays out scripted event sources with a monospace measure: batch sizes,
every word placed once and inside the line, styles, alignment, page breaks, blocks left open,
direction, language, failing and aborting sources, abort polls per soft break, pauses, line breaks, long paragraphs by both
rules of `LongBlocks`, chapters, a block's own indent and page break before it, the typesetting
rules (the indent, widows and orphans,
headings kept with the next block, chapters and anchors carried with their lines), and the
positions: every page starts at its first word or
picture, the starts never go back (also after expanded text, CJK characters and pictures), and
a page found by its start in another layout holds the word.

## Paperust dependencies

Depends on (normal dependencies):
[paperust-doc](https://github.com/paperust/paperust-doc),
[paperust-text](https://github.com/paperust/paperust-text),
[paperust-fonts](https://github.com/paperust/paperust-fonts),
[paperust-hyphen](https://github.com/paperust/paperust-hyphen).

Used by [paperust-app](https://github.com/paperust/paperust/tree/main/crates/paperust-app).

## Documentation

- [Architecture: repositories](https://paperust-site.paperust.workers.dev/developers/architecture/#repositories)
- [Architecture: the reading pipeline](https://paperust-site.paperust.workers.dev/developers/architecture/#the-reading-pipeline)
- [Features: reading](https://paperust-site.paperust.workers.dev/features/#reading)
- [Compared with other firmwares: book formats and layout](https://paperust-site.paperust.workers.dev/differences/#book-formats-and-layout)
- [Verification: snapshots](https://paperust-site.paperust.workers.dev/developers/verification/#snapshots)
- [Building: library repositories](https://paperust-site.paperust.workers.dev/developers/building/#library-repositories)

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option. It contains code derived from PapyriX
(https://github.com/bigbag/papyrix-reader, MIT, Copyright (c) 2026 Pavel Liashkov); see
[NOTICE](NOTICE).
