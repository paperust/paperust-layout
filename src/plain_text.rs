//! Paginates plain text files.
//!
//! A blank line ends a paragraph; a single line break inside a paragraph is a space. The parser
//! reads the file in chunks and can stop after a number of pages and continue later, so the
//! page cache is built in small batches. Port of `PlainTextParser` of the C++ firmware.

use std::cell::Cell;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use paperust_fonts::Style;
use paperust_hyphen::Hyphenator;
use paperust_text::{Codepoints, LANGUAGE_SAMPLE_BYTES, detect_language, normalize_nfc};

use crate::config::RenderConfig;
use crate::content::ContentParser;
use crate::encoding::{Encoding, detect_encoding};
use crate::measure::TextMeasure;
use crate::page::{Page, PageElement, TextLine};
use crate::parsed_text::{LayoutContext, MAX_WORDS_PER_BLOCK, ParsedText};

const READ_CHUNK_SIZE: usize = 4096;
/// A run of this many bytes without whitespace is cut into separate words.
const MAX_WORD_BYTES: usize = 100;

/// True if the first non-ASCII character of the word is Arabic.
fn is_arabic_word(word: &[u8]) -> bool {
    Codepoints::new(word)
        .find(|cp| *cp >= 0x80)
        .is_some_and(|cp| matches!(cp, 0x0600..=0x06FF | 0x0750..=0x077F | 0xFB50..=0xFDFF | 0xFE70..=0xFEFE))
}

/// The hyphenator for a file without markup, chosen by the letters at its start.
///
/// `sample` is the start of the file after any byte order mark, in `encoding`. Without
/// `plain_text_hyphenation` or `hyphenation` in the config only explicit hyphens break words.
pub fn text_hyphenator(config: &RenderConfig, encoding: Encoding, sample: &[u8]) -> Hyphenator {
    if !(config.hyphenation && config.plain_text_hyphenation) {
        return Hyphenator::new();
    }
    let sample = &sample[..sample.len().min(LANGUAGE_SAMPLE_BYTES)];
    let language = if encoding == Encoding::Utf8 {
        detect_language(sample)
    } else {
        // A decoded byte takes at most three UTF-8 bytes.
        let mut utf8 = Vec::with_capacity(sample.len() * 3);
        for byte in sample {
            match encoding.decode_high(*byte) {
                Some(ch) => utf8.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes()),
                None if *byte < 0x80 => utf8.push(*byte),
                None => {}
            }
        }
        detect_language(&utf8)
    };
    language.map_or_else(Hyphenator::new, Hyphenator::for_language)
}

/// The page being filled during one `parse_pages` call.
struct PageBuilder<'a> {
    page: Page,
    y: i32,
    created: u32,
    line_height: i32,
    viewport_height: i32,
    max_pages: u32,
    on_page: &'a mut dyn FnMut(Page),
}

impl PageBuilder<'_> {
    /// Adds a line, starting a new page when the current one is full. Returns false when the
    /// page limit of this batch is reached; the line is then already on the next page.
    fn add_line(&mut self, line: TextLine) -> bool {
        let mut within_limit = true;
        if self.y + self.line_height > self.viewport_height {
            (self.on_page)(std::mem::take(&mut self.page));
            self.created += 1;
            self.y = 0;
            within_limit = self.max_pages == 0 || self.created < self.max_pages;
        }
        self.page.elements.push(PageElement::Line { line, x: 0, y: self.y as i16 });
        self.y += self.line_height;
        within_limit
    }

    fn at_limit(&self) -> bool {
        self.max_pages > 0 && self.created >= self.max_pages
    }
}

/// Resumable parser of one text file.
pub struct PlainTextParser {
    path: PathBuf,
    config: RenderConfig,
    offset: u64,
    file_size: u64,
    has_more: bool,
    rtl: bool,
    encoding: Encoding,
    /// Chosen when the file is first read; the same for every batch.
    hyphenator: Hyphenator,
    // State carried from one batch to the next.
    pending_block: Option<ParsedText>,
    pending_spacing: i32,
    pending_saw_newline: bool,
    pending_partial_word: Vec<u8>,
    pending_page: Option<(Page, i32)>,
}

impl PlainTextParser {
    pub fn new(path: impl Into<PathBuf>, config: RenderConfig) -> Self {
        Self {
            path: path.into(),
            config,
            offset: 0,
            file_size: 0,
            has_more: true,
            rtl: false,
            encoding: Encoding::Utf8,
            hyphenator: Hyphenator::new(),
            pending_block: None,
            pending_spacing: 0,
            pending_saw_newline: false,
            pending_partial_word: Vec::new(),
            pending_page: None,
        }
    }

    /// Starts over from the beginning of the file.
    pub fn reset(&mut self) {
        *self = Self::new(std::mem::take(&mut self.path), self.config.clone());
    }

    fn new_block(&self) -> ParsedText {
        ParsedText::new(self.config.paragraph_alignment, self.config.indent_level, self.config.hyphenation, self.rtl)
    }

    /// Normalises a finished word and adds it to the block. The first Arabic word switches the
    /// rest of the file to right-to-left layout.
    fn add_word(&mut self, block: &mut ParsedText, word: &mut Vec<u8>) {
        normalize_nfc(word);
        if !self.rtl && is_arabic_word(word) {
            self.rtl = true;
            block.set_rtl(true);
        }
        block.add_word(std::mem::take(word), Style::Regular);
    }

    /// Lays out the whole block. Returns false if the page limit stopped it; the block then
    /// keeps the words that are not on a page yet.
    fn flush_block(
        &self,
        block: &mut Option<ParsedText>,
        builder: &mut PageBuilder,
        context: &LayoutContext,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> bool {
        let Some(text) = block.as_mut().filter(|text| !text.is_empty()) else { return true };
        let within_limit = Cell::new(true);
        text.layout_and_extract_lines(
            context,
            &mut |line| {
                if within_limit.get() && !builder.add_line(line) {
                    within_limit.set(false);
                }
            },
            true,
            &mut || !within_limit.get() || should_abort(),
        );
        if within_limit.get() {
            *block = None;
        }
        within_limit.get()
    }

    /// Saves the state of an interrupted batch.
    fn suspend(&mut self, block: Option<ParsedText>, builder: PageBuilder, partial_word: Vec<u8>, saw_newline: bool) {
        self.pending_block = block.filter(|text| !text.is_empty());
        self.pending_partial_word = partial_word;
        self.pending_saw_newline = saw_newline;
        if !builder.page.elements.is_empty() {
            self.pending_page = Some((builder.page, builder.y));
        }
    }
}

impl ContentParser for PlainTextParser {
    fn has_more_content(&self) -> bool {
        self.has_more
    }

    fn progress(&self) -> (u64, u64) {
        (self.offset, self.file_size)
    }

    fn parse_pages(
        &mut self,
        measure: &dyn TextMeasure,
        on_page: &mut dyn FnMut(Page),
        max_pages: u32,
        should_abort: &mut dyn FnMut() -> bool,
    ) -> bool {
        let Ok(mut file) = File::open(&self.path) else { return false };
        self.file_size = file.metadata().map_or(0, |meta| meta.len());

        let line_height = self.config.line_height(measure.line_height());
        let spacing = self.config.paragraph_spacing(line_height);
        let mut buffer = vec![0u8; READ_CHUNK_SIZE];

        if self.offset == 0 {
            let peeked = file.read(&mut buffer).unwrap_or(0);
            let (encoding, bom_bytes) = detect_encoding(&buffer[..peeked]);
            self.encoding = encoding;
            self.offset = bom_bytes as u64;
            self.hyphenator = text_hyphenator(&self.config, encoding, &buffer[bom_bytes.min(peeked)..peeked]);
        }
        // A copy: the context lives while `self` changes.
        let hyphenator = self.hyphenator;
        let context = LayoutContext { measure, hyphenator: &hyphenator, viewport_width: self.config.viewport_width };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return false;
        }
        let mut position = self.offset;

        let (page, y) = self.pending_page.take().unwrap_or_default();
        let mut builder = PageBuilder {
            page,
            y,
            created: 0,
            line_height,
            viewport_height: i32::from(self.config.viewport_height),
            max_pages,
            on_page,
        };
        let mut partial_word = std::mem::take(&mut self.pending_partial_word);
        let mut saw_newline = std::mem::take(&mut self.pending_saw_newline);

        // A block left unfinished by the previous batch goes first.
        let mut block = self.pending_block.take();
        if block.is_some() && !self.flush_block(&mut block, &mut builder, &context, should_abort) {
            self.suspend(block, builder, partial_word, saw_newline);
            return true;
        }
        builder.y += std::mem::take(&mut self.pending_spacing);
        let mut block = Some(block.unwrap_or_else(|| self.new_block()));

        let mut chunk_count = 0u32;
        while position < self.file_size {
            chunk_count += 1;
            if chunk_count.is_multiple_of(10) && should_abort() {
                self.pending_saw_newline = saw_newline;
                self.offset = position;
                self.has_more = true;
                return false;
            }
            let bytes_read = match file.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            let chunk_start = position;
            position += bytes_read as u64;

            for (index, &byte) in buffer[..bytes_read].iter().enumerate() {
                // Lay out an over-long paragraph in pieces instead of collecting all its words.
                if block.as_ref().is_some_and(|text| text.len() >= MAX_WORDS_PER_BLOCK) {
                    if !self.flush_block(&mut block, &mut builder, &context, should_abort) {
                        self.offset = chunk_start + index as u64;
                        self.has_more = true;
                        self.suspend(block, builder, partial_word, saw_newline);
                        return true;
                    }
                    block = Some(self.new_block());
                }

                match byte {
                    b'\r' => continue,
                    b'\n' => {
                        if !partial_word.is_empty()
                            && let Some(text) = block.as_mut()
                        {
                            self.add_word(text, &mut partial_word);
                        }
                        if !saw_newline {
                            saw_newline = true;
                            continue;
                        }
                        // A blank line: the paragraph ends.
                        if !self.flush_block(&mut block, &mut builder, &context, should_abort) {
                            self.pending_spacing = spacing;
                            self.offset = chunk_start + index as u64 + 1;
                            self.has_more = true;
                            self.suspend(block, builder, Vec::new(), true);
                            return true;
                        }
                        if block.is_none() {
                            block = Some(self.new_block());
                            builder.y += spacing;
                        }
                        continue;
                    }
                    b' ' | b'\t' => {
                        if !partial_word.is_empty()
                            && let Some(text) = block.as_mut()
                        {
                            self.add_word(text, &mut partial_word);
                        }
                        continue;
                    }
                    _ => {}
                }

                saw_newline = false;
                match (self.encoding, byte) {
                    (Encoding::Utf8, _) | (_, ..0x80) => partial_word.push(byte),
                    (encoding, _) => {
                        if let Some(ch) = encoding.decode_high(byte) {
                            partial_word.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                        }
                    }
                }

                if partial_word.len() > MAX_WORD_BYTES {
                    // Cut at a character boundary: drop trailing continuation bytes and their
                    // lead byte from the first piece.
                    let mut safe_len = partial_word.len();
                    while safe_len > 0 && partial_word[safe_len - 1] & 0xC0 == 0x80 {
                        safe_len -= 1;
                    }
                    if safe_len > 0 && partial_word[safe_len - 1] >= 0xC0 {
                        safe_len -= 1;
                    }
                    let overflow = if safe_len > 0 { partial_word.split_off(safe_len) } else { Vec::new() };
                    if let Some(text) = block.as_mut() {
                        self.add_word(text, &mut partial_word);
                    }
                    partial_word = overflow;
                }
            }

            if builder.at_limit() {
                self.offset = position;
                self.has_more = self.offset < self.file_size;
                self.suspend(block, builder, partial_word, saw_newline);
                return true;
            }
        }

        // End of file: lay out what is left.
        if !partial_word.is_empty()
            && let Some(text) = block.as_mut()
        {
            self.add_word(text, &mut partial_word);
        }
        if !self.flush_block(&mut block, &mut builder, &context, should_abort) {
            // All bytes are consumed, but the remaining lines need another batch.
            self.offset = self.file_size;
            self.has_more = true;
            self.suspend(block, builder, Vec::new(), saw_newline);
            return true;
        }
        if !builder.page.elements.is_empty() {
            (builder.on_page)(std::mem::take(&mut builder.page));
        }
        self.offset = self.file_size;
        self.has_more = false;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::BlockStyle;

    fn config(hyphenation: bool, plain_text_hyphenation: bool) -> RenderConfig {
        RenderConfig {
            font_id: 0,
            line_compression: 1.0,
            indent_level: 0,
            spacing_level: 1,
            paragraph_alignment: BlockStyle::Justified,
            hyphenation,
            plain_text_hyphenation,
            show_images: false,
            viewport_width: 464,
            viewport_height: 765,
        }
    }

    #[test]
    fn the_language_comes_from_the_decoded_sample() {
        let on = config(true, true);
        assert_eq!(
            text_hyphenator(&on, Encoding::Utf8, "Лорем-ипсум долор сит амет".as_bytes()).language(),
            Some("ru")
        );
        assert_eq!(text_hyphenator(&on, Encoding::Utf8, b"Lorem ipsum dolor").language(), Some("en"));
        // "Лорем-ипсум" in Windows-1251 and KOI8-R: not UTF-8, so only decoding reveals the letters.
        let cp1251 = [0xCB, 0xEE, 0xF0, 0xE5, 0xEC, b'-', 0xE8, 0xEF, 0xF1, 0xF3, 0xEC];
        assert_eq!(text_hyphenator(&on, Encoding::Windows1251, &cp1251).language(), Some("ru"));
        let koi8 = [0xEC, 0xCF, 0xD2, 0xC5, 0xCD, b'-', 0xC9, 0xD0, 0xD3, 0xD5, 0xCD];
        assert_eq!(text_hyphenator(&on, Encoding::Koi8R, &koi8).language(), Some("ru"));
        assert_eq!(text_hyphenator(&on, Encoding::Utf8, "1234".as_bytes()).language(), None);
    }

    #[test]
    fn either_switch_turns_patterns_off() {
        let text = "Лорем-ипсум долор сит амет".as_bytes();
        assert_eq!(text_hyphenator(&config(false, true), Encoding::Utf8, text).language(), None);
        assert_eq!(text_hyphenator(&config(true, false), Encoding::Utf8, text).language(), None);
    }
}
