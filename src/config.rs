//! Layout settings of the reader.

use crate::page::BlockStyle;

/// Everything that determines how a book is paginated. A page cache is valid only for the
/// configuration it was built with.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderConfig {
    pub font_id: i32,
    /// Factor applied to the font's line height.
    pub line_compression: f32,
    /// First-line indent: 0 none, 1 small, 2 normal, 3 large.
    pub indent_level: u8,
    /// Space between paragraphs: 1 a quarter line, 3 a full line, other values none.
    pub spacing_level: u8,
    pub paragraph_alignment: BlockStyle,
    pub hyphenation: bool,
    /// Lets text and Markdown files guess their language for hyphenation patterns. The C++
    /// reference dumps lay these files out without patterns, so page comparisons turn it off.
    pub plain_text_hyphenation: bool,
    pub show_images: bool,
    pub viewport_width: u16,
    pub viewport_height: u16,
}

/// Changes whenever this crate lays the same words out differently (other line breaks,
/// positions or pages) or stores pages differently. It is part of [`RenderConfig::cache_key`], so
/// that pages laid out by an older version are not taken for current ones.
pub const LAYOUT_VERSION: u32 = 1;

impl RenderConfig {
    /// A stable key of the settings and [`LAYOUT_VERSION`]: equal keys give equal pages for the
    /// same book and fonts. Every field is hashed explicitly, in a fixed order, so the key does
    /// not depend on how the type prints or is laid out in memory.
    pub fn cache_key(&self) -> u64 {
        // Naming every field makes a new one a compile error here until it is hashed.
        let Self {
            font_id,
            line_compression,
            indent_level,
            spacing_level,
            paragraph_alignment,
            hyphenation,
            plain_text_hyphenation,
            show_images,
            viewport_width,
            viewport_height,
        } = self;
        let alignment = match paragraph_alignment {
            BlockStyle::Justified => 0u8,
            BlockStyle::Left => 1,
            BlockStyle::Center => 2,
            BlockStyle::Right => 3,
        };
        let mut hash = Fnv::default();
        hash.write(&LAYOUT_VERSION.to_le_bytes());
        hash.write(&font_id.to_le_bytes());
        hash.write(&line_compression.to_bits().to_le_bytes());
        hash.write(&[*indent_level, *spacing_level, alignment]);
        hash.write(&[u8::from(*hyphenation), u8::from(*plain_text_hyphenation), u8::from(*show_images)]);
        hash.write(&viewport_width.to_le_bytes());
        hash.write(&viewport_height.to_le_bytes());
        hash.0
    }

    /// Height of one text line in pixels for a font line height.
    pub fn line_height(&self, font_line_height: i32) -> i32 {
        (font_line_height as f32 * self.line_compression) as i32
    }

    /// Vertical space added between paragraphs.
    pub fn paragraph_spacing(&self, line_height: i32) -> i32 {
        match self.spacing_level {
            1 => line_height / 4,
            3 => line_height,
            _ => 0,
        }
    }
}

/// 64-bit FNV-1a: small, stable across builds and platforms.
struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Fnv {
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> RenderConfig {
        RenderConfig {
            font_id: -1,
            line_compression: 1.0,
            indent_level: 2,
            spacing_level: 1,
            paragraph_alignment: BlockStyle::Justified,
            hyphenation: true,
            plain_text_hyphenation: true,
            show_images: true,
            viewport_width: 464,
            viewport_height: 760,
        }
    }

    #[test]
    fn every_setting_changes_the_cache_key() {
        let base = config().cache_key();
        assert_eq!(config().cache_key(), base, "the key is deterministic");
        let changes: [fn(&mut RenderConfig); 10] = [
            |c| c.font_id = 7,
            |c| c.line_compression = 1.1,
            |c| c.indent_level = 3,
            |c| c.spacing_level = 3,
            |c| c.paragraph_alignment = BlockStyle::Left,
            |c| c.hyphenation = false,
            |c| c.plain_text_hyphenation = false,
            |c| c.show_images = false,
            |c| c.viewport_width = 465,
            |c| c.viewport_height = 761,
        ];
        let mut keys = vec![base];
        for change in changes {
            let mut changed = config();
            change(&mut changed);
            keys.push(changed.cache_key());
        }
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), 11, "every change gives a key of its own");
    }

    /// The key is part of files on the card: it must not change between builds or platforms
    /// unless [`LAYOUT_VERSION`] or the settings do.
    #[test]
    fn the_cache_key_is_stable() {
        assert_eq!(config().cache_key(), STABLE_KEY);
    }

    const STABLE_KEY: u64 = 0x5ca8_42c9_caf2_a660;
}
