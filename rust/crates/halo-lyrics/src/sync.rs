//! Deterministic lyrics synchronization engine.
//!
//! Offset convention (strictly enforced & tested):
//! `effective_position_ms = (estimated_position_ms + global_offset_ms + track_offset_ms).max(0)`
//! Positive offsets advance lyrics earlier (useful when lyrics lag behind audio);
//! negative offsets delay lyrics later.

use std::sync::Arc;

use crate::model::{
    LyricsDocument, SyncQuality, TimingProvenance, VocalAgent, is_untimed_line_set,
};

pub const DEFAULT_FALLBACK_LINE_DURATION_MS: u64 = 5_000;
pub const DEFAULT_FALLBACK_TOKEN_DURATION_MS: u64 = 400;

#[derive(Debug, Clone, PartialEq)]
pub struct ActiveTokenState {
    pub token_index: usize,
    pub progress: f64,
    pub is_background: bool,
    pub is_syllable: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActiveLineState {
    pub line_index: usize,
    pub line_progress: f64,
    pub active_token: Option<ActiveTokenState>,
    pub agent: VocalAgent,
    pub is_background: bool,
}

/// Complete deterministic query result at a playback instant, ready for Phase 2C rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncFrame {
    pub raw_position_ms: u64,
    pub effective_position_ms: u64,
    pub primary_line_index: Option<usize>,
    pub previous_line_index: Option<usize>,
    pub next_line_index: Option<usize>,
    pub active_lines: Vec<ActiveLineState>,
    pub in_instrumental: bool,
    pub sync_quality: SyncQuality,
    pub timing_provenance: TimingProvenance,
}

impl SyncFrame {
    pub fn empty(raw_position_ms: u64, effective_position_ms: u64) -> Self {
        Self {
            raw_position_ms,
            effective_position_ms,
            primary_line_index: None,
            previous_line_index: None,
            next_line_index: None,
            active_lines: Vec::new(),
            in_instrumental: false,
            sync_quality: SyncQuality::None,
            timing_provenance: TimingProvenance::Untimed,
        }
    }
}

/// Cursor accelerating sequential frame queries to O(1) amortized time.
#[derive(Debug, Clone, Default)]
pub struct SyncCursor {
    hint_line_index: usize,
    last_position_ms: u64,
}

impl SyncCursor {
    pub fn reset(&mut self) {
        self.hint_line_index = 0;
        self.last_position_ms = 0;
    }
}

#[derive(Debug, Clone)]
pub struct SyncEngine {
    document: Option<Arc<LyricsDocument>>,
    /// Prefix max of `effective_end_ms` across `document.lines[0..=i]` for exact O(k + log N) overlap lookup.
    prefix_max_end_ms: Vec<u64>,
    global_offset_ms: i64,
    track_offset_ms: i64,
    untimed_lines: bool,
    cursor: SyncCursor,
}

impl Default for SyncEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncEngine {
    pub fn new() -> Self {
        Self {
            document: None,
            prefix_max_end_ms: Vec::new(),
            global_offset_ms: 0,
            track_offset_ms: 0,
            untimed_lines: false,
            cursor: SyncCursor::default(),
        }
    }

    pub fn set_document(&mut self, doc: Option<Arc<LyricsDocument>>) {
        self.untimed_lines = doc
            .as_ref()
            .is_some_and(|d| !d.is_synced() || is_untimed_line_set(&d.lines));
        self.prefix_max_end_ms.clear();
        if let Some(d) = doc.as_ref() {
            self.prefix_max_end_ms.reserve(d.lines.len());
            let mut running_max = 0u64;
            for line in &d.lines {
                running_max =
                    running_max.max(line.effective_end_ms(DEFAULT_FALLBACK_LINE_DURATION_MS));
                self.prefix_max_end_ms.push(running_max);
            }
        }
        self.document = doc;
        self.cursor.reset();
    }

    pub fn document(&self) -> Option<&Arc<LyricsDocument>> {
        self.document.as_ref()
    }

    pub fn clear(&mut self) {
        self.document = None;
        self.prefix_max_end_ms.clear();
        self.untimed_lines = false;
        self.track_offset_ms = 0;
        self.cursor.reset();
    }

    pub fn set_global_offset_ms(&mut self, offset_ms: i64) {
        self.global_offset_ms = offset_ms;
    }

    pub fn global_offset_ms(&self) -> i64 {
        self.global_offset_ms
    }

    pub fn total_offset_ms(&self) -> i64 {
        self.global_offset_ms.saturating_add(self.track_offset_ms)
    }

    pub fn set_track_offset_ms(&mut self, offset_ms: i64) {
        self.track_offset_ms = offset_ms;
    }

    pub fn apply_offset(&self, raw_position_ms: u64) -> u64 {
        let total_off = self.global_offset_ms.saturating_add(self.track_offset_ms);
        if total_off >= 0 {
            raw_position_ms.saturating_add(total_off as u64)
        } else {
            raw_position_ms.saturating_sub(total_off.unsigned_abs())
        }
    }

    /// Queries the synchronized lyrics frame at `raw_position_ms`.
    pub fn query(&mut self, raw_position_ms: u64) -> SyncFrame {
        let eff_pos = self.apply_offset(raw_position_ms);
        let Some(doc) = self.document.as_ref() else {
            return SyncFrame::empty(raw_position_ms, eff_pos);
        };

        if doc.instrumental {
            return SyncFrame {
                raw_position_ms,
                effective_position_ms: eff_pos,
                primary_line_index: None,
                previous_line_index: None,
                next_line_index: None,
                active_lines: Vec::new(),
                in_instrumental: true,
                sync_quality: doc.sync_quality,
                timing_provenance: doc.timing_provenance,
            };
        }

        if doc.lines.is_empty() || self.untimed_lines {
            return SyncFrame {
                raw_position_ms,
                effective_position_ms: eff_pos,
                primary_line_index: None,
                previous_line_index: None,
                next_line_index: None,
                active_lines: Vec::new(),
                in_instrumental: false,
                sync_quality: doc.sync_quality,
                timing_provenance: doc.timing_provenance,
            };
        }

        let in_instrumental = doc
            .instrumental_intervals
            .iter()
            .any(|iv| eff_pos >= iv.start_ms && eff_pos < iv.end_ms);

        let lines = &doc.lines;

        // First line whose start_ms > eff_pos gives our upper search bound.
        let upper_idx = self.locate_upper_bound(lines, eff_pos);
        self.cursor.last_position_ms = eff_pos;
        if upper_idx > 0 {
            self.cursor.hint_line_index = (upper_idx - 1).min(lines.len() - 1);
        } else {
            self.cursor.hint_line_index = 0;
        }

        if upper_idx == 0 {
            return SyncFrame {
                raw_position_ms,
                effective_position_ms: eff_pos,
                primary_line_index: None,
                previous_line_index: None,
                next_line_index: Some(0),
                active_lines: Vec::new(),
                in_instrumental: in_instrumental || lines[0].start_ms >= 6_000,
                sync_quality: doc.sync_quality,
                timing_provenance: doc.timing_provenance,
            };
        }

        // Collect ALL overlapping lines active at `eff_pos`: [start_ms, end_ms).
        // Stop early once `prefix_max_end_ms[idx] <= eff_pos` — guarantees zero drops across >32 overlaps.
        let mut active_lines = Vec::new();
        for idx in (0..upper_idx).rev() {
            if self
                .prefix_max_end_ms
                .get(idx)
                .is_some_and(|&max_end| max_end <= eff_pos)
            {
                break;
            }
            let line = &lines[idx];
            let line_end = line.effective_end_ms(DEFAULT_FALLBACK_LINE_DURATION_MS);
            if eff_pos >= line.start_ms && eff_pos < line_end {
                let span = line_end.saturating_sub(line.start_ms).max(1);
                let line_progress =
                    ((eff_pos.saturating_sub(line.start_ms)) as f64 / span as f64).clamp(0.0, 1.0);
                let active_token = if line.has_genuine_word_timing() {
                    locate_active_token(&line.tokens, eff_pos, line_end)
                } else {
                    None
                };
                active_lines.push(ActiveLineState {
                    line_index: idx,
                    line_progress,
                    active_token,
                    agent: line.agent.clone(),
                    is_background: line.is_background,
                });
            }
        }
        active_lines.reverse();

        // Choose primary active line (prefer main lead vocal over background vocal).
        let primary_line_index = active_lines
            .iter()
            .find(|l| !l.is_background)
            .or_else(|| active_lines.first())
            .map(|l| l.line_index);

        let anchor = primary_line_index.unwrap_or_else(|| upper_idx - 1);
        let previous_line_index = if anchor > 0 && primary_line_index.is_some() {
            Some(anchor - 1)
        } else if primary_line_index.is_none() {
            Some(upper_idx - 1)
        } else {
            None
        };
        let next_line_index = (upper_idx < lines.len()).then_some(upper_idx);

        SyncFrame {
            raw_position_ms,
            effective_position_ms: eff_pos,
            primary_line_index,
            previous_line_index,
            next_line_index,
            active_lines,
            in_instrumental,
            sync_quality: doc.sync_quality,
            timing_provenance: doc.timing_provenance,
        }
    }

    /// Returns index `i` such that all `lines[0..i]` have `start_ms <= pos_ms`.
    fn locate_upper_bound(&self, lines: &[crate::model::LyricLine], pos_ms: u64) -> usize {
        if self.cursor.last_position_ms <= pos_ms && self.cursor.hint_line_index < lines.len() {
            let h = self.cursor.hint_line_index;
            if lines[h].start_ms <= pos_ms {
                let next = h + 1;
                if next >= lines.len() || lines[next].start_ms > pos_ms {
                    return next;
                }
                let next2 = next + 1;
                if next2 >= lines.len() || lines[next2].start_ms > pos_ms {
                    return next2;
                }
            }
        }
        lines.partition_point(|l| l.start_ms <= pos_ms)
    }
}

fn locate_active_token(
    tokens: &[crate::model::LyricToken],
    pos_ms: u64,
    line_end_ms: u64,
) -> Option<ActiveTokenState> {
    if tokens.is_empty() {
        return None;
    }
    let upper = tokens.partition_point(|t| t.start_ms <= pos_ms);
    if upper == 0 {
        return None;
    }
    let idx = upper - 1;
    let tok = &tokens[idx];
    let tok_end = tok.end_ms.filter(|&e| e > tok.start_ms).unwrap_or_else(|| {
        tokens
            .get(idx + 1)
            .map(|n| n.start_ms.max(tok.start_ms + 1))
            .unwrap_or(line_end_ms.max(tok.start_ms + DEFAULT_FALLBACK_TOKEN_DURATION_MS))
    });
    if pos_ms >= tok_end {
        return Some(ActiveTokenState {
            token_index: idx,
            progress: 1.0,
            is_background: tok.is_background,
            is_syllable: tok.is_syllable,
        });
    }
    let span = tok_end.saturating_sub(tok.start_ms).max(1);
    let progress = ((pos_ms.saturating_sub(tok.start_ms)) as f64 / span as f64).clamp(0.0, 1.0);
    Some(ActiveTokenState {
        token_index: idx,
        progress,
        is_background: tok.is_background,
        is_syllable: tok.is_syllable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{InstrumentalInterval, LyricLine, LyricToken, LyricsFormat};

    fn sample_doc() -> Arc<LyricsDocument> {
        Arc::new(LyricsDocument {
            provider_id: "test".to_owned(),
            format: LyricsFormat::Ttml,
            sync_quality: SyncQuality::Word,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 1.0,
            matched_title: None,
            matched_artist: None,
            matched_duration_ms: Some(25_000),
            instrumental: false,
            lines: vec![
                LyricLine {
                    start_ms: 1_000,
                    end_ms: Some(3_000),
                    text: "First line".to_owned(),
                    transliteration: None,
                    translation: None,
                    agent: VocalAgent::Main,
                    is_background: false,
                    tokens: vec![
                        LyricToken {
                            start_ms: 1_000,
                            end_ms: Some(2_000),
                            text: "First ".to_owned(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 2_000,
                            end_ms: Some(3_000),
                            text: "line".to_owned(),
                            is_background: false,
                            is_syllable: false,
                        },
                    ],
                    tokens_provenance: TimingProvenance::GenuineProvider,
                },
                LyricLine {
                    start_ms: 2_200,
                    end_ms: Some(3_500),
                    text: "(Ooh overlap)".to_owned(),
                    transliteration: None,
                    translation: None,
                    agent: VocalAgent::Alternate,
                    is_background: true,
                    tokens: Vec::new(),
                    tokens_provenance: TimingProvenance::GenuineProvider,
                },
                LyricLine {
                    start_ms: 12_000,
                    end_ms: Some(15_000),
                    text: "After break".to_owned(),
                    transliteration: None,
                    translation: None,
                    agent: VocalAgent::Main,
                    is_background: false,
                    tokens: Vec::new(),
                    tokens_provenance: TimingProvenance::GenuineProvider,
                },
            ],
            instrumental_intervals: vec![InstrumentalInterval {
                start_ms: 3_500,
                end_ms: 12_000,
            }],
            attribution: None,
        })
    }

    #[test]
    fn boundaries_overlapping_vocals_offset_and_instrumental() {
        let mut engine = SyncEngine::new();
        engine.set_document(Some(sample_doc()));

        // Exact boundary before start -> None active.
        assert_eq!(engine.query(999).primary_line_index, None);

        // Exact boundary start_ms == 1000 -> progress 0.0 on line 0 token 0.
        let f0 = engine.query(1_000);
        assert_eq!(f0.primary_line_index, Some(0));
        assert_eq!(f0.active_lines[0].line_progress, 0.0);
        assert_eq!(
            f0.active_lines[0]
                .active_token
                .as_ref()
                .unwrap()
                .token_index,
            0
        );

        // Overlapping window at 2500ms: both lead (index 0, token 1 @ 0.5) and bg (index 1) active!
        let f_ov = engine.query(2_500);
        assert_eq!(f_ov.primary_line_index, Some(0));
        assert_eq!(f_ov.active_lines.len(), 2);
        let t1 = f_ov.active_lines[0].active_token.as_ref().unwrap();
        assert_eq!(t1.token_index, 1);
        assert!((t1.progress - 0.5).abs() < 1e-6);
        assert!(f_ov.active_lines[1].is_background);

        // Instrumental gap at 6000ms.
        let f_inst = engine.query(6_000);
        assert!(f_inst.in_instrumental);
        assert!(f_inst.active_lines.is_empty());

        // Positive offset +500ms advances effective clock from 11_500 -> 12_000, activating line 2 early.
        engine.set_global_offset_ms(500);
        let f_off = engine.query(11_500);
        assert_eq!(f_off.effective_position_ms, 12_000);
        assert_eq!(f_off.primary_line_index, Some(2));

        // Negative offset -1000ms delays 12_000 -> 11_000 (back into instrumental).
        engine.set_global_offset_ms(-1_000);
        let f_neg = engine.query(12_000);
        assert_eq!(f_neg.effective_position_ms, 11_000);
        assert!(f_neg.in_instrumental);
    }

    #[test]
    fn long_duration_overlap_across_more_than_32_intervening_lines_is_never_dropped() {
        // Line 0 spans [1_000, 60_000), overlapped by 45 consecutive 1-second lines [2_000..47_000).
        let mut lines = vec![LyricLine {
            start_ms: 1_000,
            end_ms: Some(60_000),
            text: "Sustained lead vocal".to_owned(),
            transliteration: None,
            translation: None,
            agent: VocalAgent::Main,
            is_background: false,
            tokens: Vec::new(),
            tokens_provenance: TimingProvenance::GenuineProvider,
        }];
        for k in 0..45u64 {
            let s = 2_000 + k * 1_000;
            lines.push(LyricLine {
                start_ms: s,
                end_ms: Some(s + 900),
                text: format!("(Adlib {k})"),
                transliteration: None,
                translation: None,
                agent: VocalAgent::Alternate,
                is_background: true,
                tokens: Vec::new(),
                tokens_provenance: TimingProvenance::GenuineProvider,
            });
        }
        let doc = Arc::new(LyricsDocument {
            provider_id: "test".to_owned(),
            format: LyricsFormat::Ttml,
            sync_quality: SyncQuality::Line,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 1.0,
            matched_title: None,
            matched_artist: None,
            matched_duration_ms: Some(65_000),
            instrumental: false,
            lines,
            instrumental_intervals: Vec::new(),
            attribution: None,
        });

        let mut engine = SyncEngine::new();
        engine.set_document(Some(doc));

        // Query at 45_500ms: both Line 0 (distance = 44 lines back!) AND Adlib 43 (index 44) must be active.
        let frame = engine.query(45_500);
        let active_indices: Vec<usize> = frame.active_lines.iter().map(|a| a.line_index).collect();
        assert_eq!(active_indices, vec![0, 44]);
        assert_eq!(frame.primary_line_index, Some(0));
    }
}
