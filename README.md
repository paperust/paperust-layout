# paperust-layout

Line breaking, justification, pagination, plain text with its encodings, and the `ContentParser` trait.

The text layout of [Paperust](https://github.com/paperust/paperust), an independent project for
[Xteink](https://www.xteink.com) e-paper readers. It turns the words of a paragraph into
positioned lines and stacks the lines into pages, in bounded memory, and defines the interface
every book format implements. The parsers of [paperust-formats](https://github.com/paperust/paperust-formats) feed it, and
[paperust-app](https://github.com/paperust/paperust/tree/main/crates/paperust-app) uses its configuration and pages to
keep the pages of a book on the SD card (its own page cache).

## Features

- `ParsedText`: greedy line filling of one block (a paragraph or a heading) with hyphenation,
  justification (`BlockStyle::Justified`, `Left`, `Center`, `Right`), first-line indent and
  right-to-left lines. Attaching punctuation stays with the previous word, a line may break
  between any two CJK characters, soft hyphens are break points, and with hyphenation on, words
  wider than the line are split before layout. Lines are taken off the front as they are
  emitted, so an interrupted layout keeps exactly the words that are not on a page yet.
- `LayoutContext` brings the measure, the `Hyphenator` of
  [paperust-hyphen](https://github.com/paperust/paperust-hyphen) and the viewport width.
- `TextMeasure` is the font metrics trait; `FontMeasure` implements it over a `FontFamily` of
  [paperust-fonts](https://github.com/paperust/paperust-fonts) as the renderer draws: the box of
  the drawn glyphs, with Arabic and Thai shaped.
- `Page`, `PageElement` (a `Line` of `LineWord`s, or an `Image` with the path of a converted
  BMP), `TextLine` with the range of source words it holds.
- `Paginator`: the one page filler of the document events of
  [paperust-doc](https://github.com/paperust/paperust-doc). It pulls events from an `EventSource`
  and lays them out: a `ParsedText` per block (alignment from the event or the reader's setting,
  inline styles to font styles, the language's hyphenation patterns when
  `RenderConfig::hyphenation` is on, right-to-left from a `Direction` event on), the paragraph
  spacing after a block with words, page breaks, and a page limit per batch after which it
  continues exactly where it stopped. The work of an event is a short queue of steps, so it
  never keeps borrowed event text and the batch size does not change the pages.
  `Paginated` pairs a source with it as a `ContentParser`. Plain text goes through it; the other
  formats move onto it one by one (`docs/DOC_IR.md` of the paperust repository).
- `ContentParser`: the trait of a book parser, resumable in batches: `parse_pages` with a page
  limit and a `should_abort` callback, `has_more_content`, `progress` and `sections`
  (`Section`: the first page and title of a chapter).
- `PlainTextParser`: plain text files read in 4 KiB chunks; a blank line ends a paragraph, the
  first Arabic word switches the file to right-to-left. `text_hyphenator` picks the hyphenation
  language from the start of a file when `RenderConfig::hyphenation` is on.
- `detect_encoding` and `Encoding`: UTF-8 (with or without a byte order mark), Windows-1251,
  KOI8-R and Windows-1252 told apart by byte statistics; ISO-8859-1 by label only
  (`Encoding::from_label`, for XML declarations and `charset`).
- `RenderConfig`: everything that determines pagination (font, line compression, indent,
  paragraph spacing, alignment, hyphenation, images, viewport). `cache_key` hashes every field
  and `LAYOUT_VERSION` in a fixed order; `LAYOUT_VERSION` changes whenever the crate lays the
  same words out differently, so caches of an older layout are not reused.

## Limits and security

- A block longer than `MAX_WORDS_PER_BLOCK` (512) words is laid out in windows of that size, so
  working memory stays bounded for a "paragraph" of any length.
- `PlainTextParser` cuts a run of more than 100 bytes without white space into separate words,
  at a character boundary.
- `MAX_SECTIONS` (1000) chapters are kept per book and `MAX_SECTION_TITLE_BYTES` (120) bytes per
  title; `Section::push_title_word` enforces the second, the format parsers the first.
- No `unsafe` code (`unsafe_code = "forbid"` in `[workspace.lints.rust]`), and no `unwrap`,
  `expect` or `panic!` outside tests.
- The crate has no fuzz targets of its own; the `txt` target and the hostile books of
  paperust-formats run `PlainTextParser` and the line breaking on hostile input.

## Usage

```rust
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
}

fn main() {
    let hyphenator = Hyphenator::for_language("en");
    let context = LayoutContext { measure: &Monospace, hyphenator: &hyphenator, viewport_width: 200 };

    // Justified, normal indent, hyphenation on, left to right.
    let mut block = ParsedText::new(BlockStyle::Justified, 2, true, false);
    for word in "Lorem ipsum dolor sit amet, consectetur adipiscing elit.".split(' ') {
        block.add_word(word.as_bytes().to_vec(), Style::Regular);
    }

    let mut lines = Vec::new();
    let finished = block.layout_and_extract_lines(&context, &mut |line| lines.push(line), true, &mut || false);
    assert!(finished && block.is_empty());
    for line in &lines {
        let words: Vec<_> = line.words.iter().map(|word| String::from_utf8_lossy(&word.text)).collect();
        println!("{}", words.join(" "));
    }
}
```

A book is paginated through a `ContentParser`, for example `PlainTextParser::new(path, config)`:
call `parse_pages(&measure, &mut on_page, 5, &mut should_abort)` while `has_more_content()` is
true. The pages do not depend on the batch size.

## Building and testing

All tools come from the Nix dev shell (`flake.nix`).

```sh
nix develop -c just check   # cargo fmt --check, clippy -D warnings, tests
nix develop -c just test    # tests only
nix develop -c just bless   # rewrite the page snapshot in the paperust-formats checkout
```

The other Paperust libraries are git dependencies on `github.com/paperust/*`. To build this
crate, check out every library repository next to this one (Cargo loads every patch, so all of
them must be present) and run `nix develop -c just siblings` once in the
[paperust](https://github.com/paperust/paperust) checkout. It installs the shared Cargo
configuration as `.cargo/config.toml` in the parent directory, which patches the git
dependencies to the sibling checkouts and sets the test-data directories that tests read from
other repositories. See [Development setup](https://github.com/paperust/paperust#development-setup)
and [Library repositories](https://paperust-site.paperust.workers.dev/developers/building/#library-repositories).

`tests/pages.rs` reads `PAPERUST_FORMATS_DIR`, the paperust-formats checkout. `just bless`
(`PAPERUST_BLESS=1 cargo test`) writes its pages over `testdata/golden/pages/reference.txt.txt`
there instead of comparing; commit that change in paperust-formats.

CI (`.github/workflows/check.yaml`) checks out every library repository and the `tools/siblings`
folder of the firmware repository next to this one, with `SIBLINGS_TOKEN`, installs the shared
configuration and runs `nix develop -c just check`.

## Test data

This repository has no snapshots of its own. Its only test data is `testdata/fonts`:
the small reader face of the Paperust firmware (Roboto, 2 bits per pixel) in regular, bold and
italic, copied from
[paperust-builtin-fonts](https://github.com/paperust/paperust/tree/main/crates/paperust-builtin-fonts),
which the tests measure with. `tests/pages.rs` paginates
`testdata/books/reference.txt` of paperust-formats with `PlainTextParser` and compares the pages
line by line with the snapshot `testdata/golden/pages/reference.txt.txt` there, laid out with
hyphenation on. It also checks that batches of 1, 5 and unlimited pages give the same pages, and
that hyphenation patterns chosen from the text change line breaks without adding pages.

The page snapshots are the project's own (architecture review, D2: no parity with PapyriX) and
live in paperust-formats. The unit tests in `src/` cover encoding detection, the shaped measure and line breaking.
`tests/paginator.rs` lays out scripted event sources with a monospace measure: batch sizes,
every word placed once and inside the line, styles, alignment, page breaks, blocks left open,
direction, language, failing and aborting sources, pauses and long paragraphs.

## Paperust dependencies

Depends on (normal dependencies):
[paperust-doc](https://github.com/paperust/paperust-doc),
[paperust-text](https://github.com/paperust/paperust-text),
[paperust-fonts](https://github.com/paperust/paperust-fonts),
[paperust-hyphen](https://github.com/paperust/paperust-hyphen).

Used by [paperust-formats](https://github.com/paperust/paperust-formats) and
[paperust-app](https://github.com/paperust/paperust/tree/main/crates/paperust-app).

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
