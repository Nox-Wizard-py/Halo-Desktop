//! Unified renderer-independent lyrics domain model.

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

/// Synchronization granularity supplied genuinely by the source.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SyncQuality {
    #[default]
    None = 0,
    Unsynchronized = 1,
    Line = 2,
    Word = 3,
    Syllable = 4,
}

/// Distinguishes genuine provider timings from derived or interpolated timings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimingProvenance {
    #[default]
    Untimed,
    GenuineProvider,
    InferredFromLine,
    Interpolated,
    Mixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LyricsFormat {
    #[default]
    Unknown,
    PlainText,
    Lrc,
    EnhancedLrc,
    Ttml,
    StructuredJson,
    QqKaraoke,
    KugouKrc,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VocalAgent {
    #[default]
    Unspecified,
    Main,
    Alternate,
    Unison,
    Custom(String),
}

/// Word or syllable timing unit within a [`LyricLine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricToken {
    pub start_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
    pub text: String,
    #[serde(default)]
    pub is_background: bool,
    #[serde(default)]
    pub is_syllable: bool,
}

impl LyricToken {
    /// Checked token duration in milliseconds (`None` if missing or negative).
    pub fn duration_ms(&self) -> Option<u64> {
        self.end_ms.and_then(|end| end.checked_sub(self.start_ms))
    }

    pub fn effective_end_ms(&self, fallback_duration_ms: u64) -> u64 {
        self.end_ms
            .filter(|&e| e >= self.start_ms)
            .unwrap_or_else(|| self.start_ms.saturating_add(fallback_duration_ms))
    }
}

/// Single normalized lyric line (supporting overlapping vocals and agents).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricLine {
    pub start_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transliteration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translation: Option<String>,
    #[serde(default)]
    pub agent: VocalAgent,
    #[serde(default)]
    pub is_background: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tokens: Vec<LyricToken>,
    #[serde(default)]
    pub tokens_provenance: TimingProvenance,
}

impl LyricLine {
    /// Checked line duration in milliseconds (`None` if unclosed or inverted).
    pub fn duration_ms(&self) -> Option<u64> {
        self.end_ms.and_then(|end| end.checked_sub(self.start_ms))
    }

    pub fn effective_end_ms(&self, fallback_duration_ms: u64) -> u64 {
        self.end_ms
            .filter(|&e| e >= self.start_ms)
            .unwrap_or_else(|| self.start_ms.saturating_add(fallback_duration_ms))
    }

    /// True only if tokens came genuinely from a provider rather than interpolation.
    pub fn has_genuine_word_timing(&self) -> bool {
        !self.tokens.is_empty()
            && matches!(
                self.tokens_provenance,
                TimingProvenance::GenuineProvider | TimingProvenance::Mixed
            )
    }

    pub fn is_rtl(&self) -> bool {
        is_rtl_text(&self.text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstrumentalInterval {
    pub start_ms: u64,
    pub end_ms: u64,
}

impl InstrumentalInterval {
    pub fn duration_ms(self) -> u64 {
        self.end_ms.saturating_sub(self.start_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAttribution {
    pub provider_id: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// Complete normalized lyrics document returned by providers/cache and queried by the sync engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LyricsDocument {
    pub provider_id: String,
    pub format: LyricsFormat,
    pub sync_quality: SyncQuality,
    pub timing_provenance: TimingProvenance,
    pub match_confidence: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_duration_ms: Option<u64>,
    #[serde(default)]
    pub instrumental: bool,
    #[serde(default)]
    pub lines: Vec<LyricLine>,
    #[serde(default)]
    pub instrumental_intervals: Vec<InstrumentalInterval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<ProviderAttribution>,
}

impl LyricsDocument {
    pub fn is_synced(&self) -> bool {
        matches!(
            self.sync_quality,
            SyncQuality::Line | SyncQuality::Word | SyncQuality::Syllable
        )
    }

    pub fn is_word_or_syllable_synced(&self) -> bool {
        matches!(self.sync_quality, SyncQuality::Word | SyncQuality::Syllable)
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && !self.instrumental
    }

    /// Plain-text representation preserving line order.
    pub fn to_plain_text(&self) -> String {
        self.lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Preserves Unicode text canonically (NFC) while trimming outer whitespace.
pub fn normalize_unicode_nfc(text: &str) -> String {
    text.trim().nfc().collect()
}

/// Returns `true` when the text contains Arabic, Hebrew, Syriac, or Thaana RTL codepoints.
pub fn is_rtl_text(text: &str) -> bool {
    text.chars().any(|ch| {
        let cp = ch as u32;
        (0x0590..=0x08FF).contains(&cp)
            || (0xFB1D..=0xFDFF).contains(&cp)
            || (0xFE70..=0xFEFF).contains(&cp)
    })
}

/// Returns `true` when every cue shares the exact same start timestamp across >= 2 lines
/// (e.g. untimed transcripts masquerading as timestamped cues).
pub fn is_untimed_line_set(lines: &[LyricLine]) -> bool {
    if lines.len() < 2 {
        return false;
    }
    let first = lines[0].start_ms;
    lines.iter().all(|l| l.start_ms == first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtl_and_nfc_preserve_unicode_correctly() {
        assert!(is_rtl_text("مرحبا بالعالم"));
        assert!(is_rtl_text("שלום עולם"));
        assert!(!is_rtl_text("夜に駆ける / Hello world"));

        // Decomposed 'e' + combining acute accent -> composed NFC 'é'.
        let decomposed = "  Cafe\u{0301} del Mar  ";
        assert_eq!(normalize_unicode_nfc(decomposed), "Caf\u{00e9} del Mar");
    }

    #[test]
    fn sync_quality_ordering_and_checked_durations() {
        assert!(SyncQuality::Syllable > SyncQuality::Word);
        assert!(SyncQuality::Word > SyncQuality::Line);
        assert!(SyncQuality::Line > SyncQuality::Unsynchronized);

        let token = LyricToken {
            start_ms: 1500,
            end_ms: Some(1200), // malformed inverted end timestamp
            text: "test".to_owned(),
            is_background: false,
            is_syllable: false,
        };
        assert_eq!(token.duration_ms(), None);
        assert_eq!(token.effective_end_ms(400), 1900);
    }
}
