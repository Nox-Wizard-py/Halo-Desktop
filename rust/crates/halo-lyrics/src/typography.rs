//! Unicode UAX #29 extended grapheme cluster indexing for typography & animations.
//!
//! Ensures character reveals, word spans, and UTF-16 DirectWrite ranges never
//! split surrogate pairs, combining diacritics, Indic conjuncts, or ZWJ emoji.

use unicode_segmentation::UnicodeSegmentation;

use crate::model::LyricLine;

/// Byte and UTF-16 code unit coordinates for one Unicode extended grapheme cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphemeSpan {
    pub grapheme_index: usize,
    pub byte_start: usize,
    pub byte_end: usize,
    pub utf16_start: u32,
    pub utf16_len: u32,
}

/// Grapheme range matched for one word or syllable token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenGraphemeSpan {
    pub byte_start: usize,
    pub byte_end: usize,
    pub grapheme_start: usize,
    pub grapheme_end: usize,
    pub utf16_start: u32,
    pub utf16_len: u32,
}

/// Pre-indexed grapheme map connecting UTF-8 bytes, grapheme indices, and UTF-16 code units.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IndexedText {
    spans: Vec<GraphemeSpan>,
    total_bytes: usize,
    total_utf16: u32,
}

impl IndexedText {
    /// Builds an extended grapheme cluster map for `text`.
    pub fn from_text(text: &str) -> Self {
        let mut spans = Vec::new();
        let mut utf16_cursor: u32 = 0;

        for (idx, (byte_start, cluster)) in text.grapheme_indices(true).enumerate() {
            let byte_end = byte_start + cluster.len();
            let u16_len = cluster.encode_utf16().count() as u32;
            spans.push(GraphemeSpan {
                grapheme_index: idx,
                byte_start,
                byte_end,
                utf16_start: utf16_cursor,
                utf16_len: u16_len,
            });
            utf16_cursor = utf16_cursor.saturating_add(u16_len);
        }

        Self {
            spans,
            total_bytes: text.len(),
            total_utf16: utf16_cursor,
        }
    }

    pub fn grapheme_count(&self) -> usize {
        self.spans.len()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn total_utf16_len(&self) -> u32 {
        self.total_utf16
    }

    pub fn spans(&self) -> &[GraphemeSpan] {
        &self.spans
    }

    /// Returns the exclusive UTF-16 end offset after `prefix_graphemes` clusters (clamped).
    pub fn utf16_end_for_prefix(&self, prefix_graphemes: usize) -> u32 {
        if prefix_graphemes == 0 || self.spans.is_empty() {
            return 0;
        }
        if prefix_graphemes >= self.spans.len() {
            return self.total_utf16;
        }
        self.spans[prefix_graphemes].utf16_start
    }

    /// Returns the exclusive UTF-8 byte end offset after `prefix_graphemes` clusters (clamped).
    pub fn byte_end_for_prefix(&self, prefix_graphemes: usize) -> usize {
        if prefix_graphemes == 0 || self.spans.is_empty() {
            return 0;
        }
        if prefix_graphemes >= self.spans.len() {
            return self.total_bytes;
        }
        self.spans[prefix_graphemes].byte_start
    }

    /// Maps a grapheme slice `[start_g, end_g)` to `(utf16_start, utf16_len)`, clamping safely.
    pub fn utf16_range_for_slice(&self, start_g: usize, end_g: usize) -> (u32, u32) {
        let len = self.spans.len();
        let s = start_g.min(len);
        let e = end_g.min(len);
        if s >= e {
            let anchor = if s == len {
                self.total_utf16
            } else {
                self.spans[s].utf16_start
            };
            return (anchor, 0);
        }
        let u16_start = self.spans[s].utf16_start;
        let u16_end = if e == len {
            self.total_utf16
        } else {
            self.spans[e].utf16_start
        };
        (u16_start, u16_end.saturating_sub(u16_start))
    }

    /// Maps a UTF-8 byte range `[byte_start, byte_end)` onto whole enclosing grapheme indices.
    pub fn grapheme_range_for_bytes(&self, byte_start: usize, byte_end: usize) -> (usize, usize) {
        if self.spans.is_empty() || byte_start >= byte_end || byte_start >= self.total_bytes {
            let idx = if byte_start >= self.total_bytes {
                self.spans.len()
            } else {
                self.spans
                    .partition_point(|g| g.byte_end <= byte_start)
                    .min(self.spans.len())
            };
            return (idx, idx);
        }

        let clamped_end = byte_end.min(self.total_bytes);
        let g_start = self
            .spans
            .partition_point(|g| g.byte_end <= byte_start)
            .min(self.spans.len());
        let g_end = self
            .spans
            .partition_point(|g| g.byte_start < clamped_end)
            .max(g_start)
            .min(self.spans.len());
        (g_start, g_end)
    }
}

/// Aligns normalized lyric word/syllable tokens onto whole grapheme and UTF-16 boundaries.
pub fn align_tokens_to_graphemes(
    line: &LyricLine,
) -> (String, IndexedText, Vec<TokenGraphemeSpan>) {
    if line.tokens.is_empty() {
        let indexed = IndexedText::from_text(&line.text);
        return (line.text.clone(), indexed, Vec::new());
    }

    let line_indexed = IndexedText::from_text(&line.text);
    let mut byte_cursor = 0usize;
    let mut spans = Vec::with_capacity(line.tokens.len());
    let mut all_matched = true;

    for tok in &line.tokens {
        let needle = if line.text[byte_cursor..].contains(&tok.text) {
            tok.text.as_str()
        } else {
            tok.text.trim()
        };

        if needle.is_empty() {
            let (g_pos, _) = line_indexed.grapheme_range_for_bytes(byte_cursor, byte_cursor);
            let (u16_start, _) = line_indexed.utf16_range_for_slice(g_pos, g_pos);
            spans.push(TokenGraphemeSpan {
                byte_start: byte_cursor,
                byte_end: byte_cursor,
                grapheme_start: g_pos,
                grapheme_end: g_pos,
                utf16_start: u16_start,
                utf16_len: 0,
            });
            continue;
        }

        if let Some(rel) = line.text[byte_cursor..].find(needle) {
            let b_start = byte_cursor + rel;
            let b_end = b_start + needle.len();
            let (g_start, g_end) = line_indexed.grapheme_range_for_bytes(b_start, b_end);
            let (u16_start, u16_len) = line_indexed.utf16_range_for_slice(g_start, g_end);
            spans.push(TokenGraphemeSpan {
                byte_start: b_start,
                byte_end: b_end,
                grapheme_start: g_start,
                grapheme_end: g_end,
                utf16_start: u16_start,
                utf16_len: u16_len,
            });
            byte_cursor = b_end;
        } else {
            all_matched = false;
            break;
        }
    }

    if all_matched && !spans.is_empty() {
        return (line.text.clone(), line_indexed, spans);
    }

    // Fallback: synthesize canonical text directly from ordered tokens so every token aligns.
    let mut rebuilt = String::new();
    let mut raw_byte_ranges = Vec::with_capacity(line.tokens.len());
    for (idx, tok) in line.tokens.iter().enumerate() {
        let part = tok.text.as_str();
        if idx > 0 && !rebuilt.ends_with(' ') && !part.starts_with(' ') && !tok.is_syllable {
            rebuilt.push(' ');
        }
        let b_start = rebuilt.len();
        rebuilt.push_str(part);
        raw_byte_ranges.push((b_start, rebuilt.len()));
    }

    let rebuilt_idx = IndexedText::from_text(&rebuilt);
    let aligned = raw_byte_ranges
        .into_iter()
        .map(|(b_start, b_end)| {
            let (g_start, g_end) = rebuilt_idx.grapheme_range_for_bytes(b_start, b_end);
            let (u16_start, u16_len) = rebuilt_idx.utf16_range_for_slice(g_start, g_end);
            TokenGraphemeSpan {
                byte_start: b_start,
                byte_end: b_end,
                grapheme_start: g_start,
                grapheme_end: g_end,
                utf16_start: u16_start,
                utf16_len: u16_len,
            }
        })
        .collect();

    (rebuilt, rebuilt_idx, aligned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LyricToken, TimingProvenance, VocalAgent};

    #[test]
    fn grapheme_clusters_preserve_combining_indic_rtl_cjk_and_zwj_emoji() {
        // Latin combining: "cafe\u{0301}" -> 4 graphemes, 5 UTF-16 units
        let latin = IndexedText::from_text("cafe\u{0301}");
        assert_eq!(latin.grapheme_count(), 4);
        assert_eq!(latin.utf16_end_for_prefix(4), 5);
        assert_eq!(&"cafe\u{0301}"[..latin.byte_end_for_prefix(3)], "caf");

        // Bengali / Devanagari Indic conjuncts ("বাংলা" = bangla, "क्ष" = ksha)
        let bn = IndexedText::from_text("বাংলা");
        assert!(bn.grapheme_count() >= 2 && bn.grapheme_count() < "বাংলা".chars().count());
        let hi = IndexedText::from_text("क्ष");
        assert_eq!(hi.grapheme_count(), 1);
        assert_eq!(hi.total_utf16_len(), 3);

        // Arabic, Hebrew & mixed-direction BiDi text
        let bidi_text = "Stage 0 مرحبا שלום 123";
        let bidi = IndexedText::from_text(bidi_text);
        assert_eq!(bidi.grapheme_count(), 22);
        assert_eq!(
            bidi.utf16_range_for_slice(8, 13),
            (8, "مرحبا".encode_utf16().count() as u32)
        );

        // CJK characters
        let cjk = IndexedText::from_text("夜に駆ける東京");
        assert_eq!(cjk.grapheme_count(), 7);
        assert_eq!(cjk.total_utf16_len(), 7);

        // Emoji skin tone ("👍🏽": 2 code points, 4 UTF-16 units, 1 grapheme)
        let thumb = IndexedText::from_text("👍🏽!");
        assert_eq!(thumb.grapheme_count(), 2);
        assert_eq!(thumb.utf16_range_for_slice(0, 1), (0, 4));
        assert_eq!(thumb.utf16_range_for_slice(1, 2), (4, 1));

        // ZWJ family emoji ("👨‍👩‍👧‍👦": 7 code points, 11 UTF-16 units, 1 grapheme)
        let family = IndexedText::from_text("👨‍👩‍👧‍👦");
        assert_eq!(family.grapheme_count(), 1);
        assert_eq!(family.total_utf16_len(), 11);
        assert_eq!(family.utf16_end_for_prefix(0), 0);
        assert_eq!(family.utf16_end_for_prefix(1), 11);
        assert_eq!(family.utf16_end_for_prefix(99), 11);
    }

    #[test]
    fn empty_strings_clamped_ranges_and_malformed_tokens_are_safe() {
        let empty = IndexedText::from_text("");
        assert_eq!(empty.grapheme_count(), 0);
        assert_eq!(empty.total_utf16_len(), 0);
        assert_eq!(empty.utf16_end_for_prefix(0), 0);
        assert_eq!(empty.utf16_end_for_prefix(10), 0);
        assert_eq!(empty.byte_end_for_prefix(5), 0);
        assert_eq!(empty.utf16_range_for_slice(3, 1), (0, 0));
        assert_eq!(empty.grapheme_range_for_bytes(2, 5), (0, 0));

        // Malformed tokens that don't match `line.text` verbatim fall back deterministically
        let line = LyricLine {
            start_ms: 1000,
            end_ms: Some(3000),
            text: "Wrong source line".to_string(),
            transliteration: None,
            translation: None,
            agent: VocalAgent::Main,
            is_background: false,
            tokens: vec![
                LyricToken {
                    start_ms: 1000,
                    end_ms: Some(1500),
                    text: "👨‍👩‍👧‍👦".to_string(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 1500,
                    end_ms: None,
                    text: "".to_string(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 1600,
                    end_ms: Some(2000),
                    text: "👍🏽".to_string(),
                    is_background: false,
                    is_syllable: false,
                },
            ],
            tokens_provenance: TimingProvenance::GenuineProvider,
        };

        let (text, idx, spans) = align_tokens_to_graphemes(&line);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].grapheme_end - spans[0].grapheme_start, 1);
        assert_eq!(spans[0].utf16_start, 0);
        assert_eq!(spans[0].utf16_len, 11);
        assert_eq!(spans[1].utf16_len, 0);
        assert_eq!(spans[2].grapheme_end - spans[2].grapheme_start, 1);
        assert_eq!(spans[2].utf16_len, 4);
        assert_eq!(idx.total_utf16_len(), text.encode_utf16().count() as u32);
    }
}
