//! Substage 3B: Code fullscreen monospace syntax-inspired lyrics renderer.
//!
//! Uses complete Unicode UAX #29 grapheme boundaries for typewriter reveal and caches both
//! formatted line token ranges and shaped `IDWriteTextLayout` objects via `TypographyEngine`.

use std::collections::HashMap;

use crate::animation::{clamp_dt, exp_damp};
use crate::coordinator::{SyncEvalResult, TrackHeaderInfo};
use crate::model::{LyricLine, LyricsDocument, SyncQuality};
use crate::overlay::LyricsRenderStyle;
use crate::style_renderer::eval_token_progress;
use crate::sync::ActiveLineState;
use crate::typography::{IndexedText, align_tokens_to_graphemes};

const MAX_FORMATTED_CACHE: usize = 64;

pub const CODE_CENTER_Y_RATIO: f32 = 0.569;
pub const CODE_CONTEXT_ROWS: usize = 3;
pub const CODE_ROW_PITCH_MULT: f32 = 2.1;
pub const CODE_SCROLL_TAU_SEC: f32 = 0.11;
pub const CODE_CARET_WIDTH_EM: f32 = 0.42;
pub const CODE_CARET_HEIGHT_EM: f32 = 1.15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattedCodeLine {
    pub full_text: String,
    pub payload_u16_start: u32,
    pub payload_u16_len: u32,
    pub indexed_payload: IndexedText,
    pub is_rtl: bool,
    pub is_comment: bool,
}

impl FormattedCodeLine {
    pub fn format_row(raw_text: &str, is_rtl: bool, is_active: bool, line_idx: usize) -> Self {
        let body = raw_text.trim().to_ascii_lowercase();
        let indexed_payload = IndexedText::from_text(&body);
        let mut row = Self {
            full_text: body,
            payload_u16_start: 0,
            payload_u16_len: indexed_payload.total_utf16_len(),
            indexed_payload,
            is_rtl,
            is_comment: false,
        };
        // The reference alternates comments, dotted names and calls. Its selector is unknown.
        if !is_rtl && !row.full_text.is_empty() {
            if line_idx % 4 == 2 {
                row.is_comment = true;
                row.full_text.insert_str(0, "// ");
                row.payload_u16_start = 3;
            } else if !is_active {
                let words: Vec<_> = row
                    .full_text
                    .split_whitespace()
                    .map(|word| {
                        word.trim_matches([',', '.', '!', '?', ':', ';', '(', ')', '"', '/'])
                    })
                    .filter(|word| !word.is_empty())
                    .collect();
                if words.is_empty() {
                    return row;
                }
                row.full_text = if line_idx % 4 == 1 && words.len() > 1 {
                    format!("{}({});", words[0], words[1..].join(", "))
                } else {
                    words.join(".")
                };
            }
        }
        row
    }
}

/// Computes whole UAX #29 grapheme count revealed at `pos_ms` without ever splitting clusters.
pub fn compute_code_revealed_graphemes(
    line: &LyricLine,
    formatted_payload: &IndexedText,
    sync_quality: SyncQuality,
    pos_ms: u64,
    active_state: Option<&ActiveLineState>,
) -> usize {
    let total_g = formatted_payload.grapheme_count();
    if total_g == 0 {
        return 0;
    }

    if matches!(sync_quality, SyncQuality::Word | SyncQuality::Syllable) && !line.tokens.is_empty()
    {
        let (canonical, indexed, aligned) = align_tokens_to_graphemes(line);
        let target_total = indexed.grapheme_count().min(total_g);
        let _ = canonical;
        let mut revealed = 0usize;

        for (idx, span) in aligned.iter().enumerate() {
            let tok = &line.tokens[idx];
            if pos_ms < tok.start_ms {
                if let Some(act) = active_state.and_then(|s| s.active_token.as_ref())
                    && idx < act.token_index
                {
                    revealed = span.grapheme_end.min(target_total);
                }
                break;
            }
            let p = eval_token_progress(tok.start_ms, tok.end_ms, pos_ms);
            if p >= 0.999 {
                revealed = if idx + 1 == aligned.len() {
                    total_g
                } else {
                    span.grapheme_end.min(target_total)
                };
            } else {
                let tok_g = span.grapheme_end.saturating_sub(span.grapheme_start);
                let partial = (p * tok_g as f32).floor().max(0.0) as usize;
                revealed = span
                    .grapheme_start
                    .saturating_add(partial)
                    .min(target_total);
                break;
            }
        }
        return revealed.min(total_g);
    }

    if matches!(sync_quality, SyncQuality::Line) {
        let dur_p = if let Some(act) = active_state {
            (act.line_progress as f32).clamp(0.0, 1.0)
        } else {
            eval_token_progress(line.start_ms, line.end_ms, pos_ms)
        };
        return ((dur_p * total_g as f32).floor().max(0.0) as usize).min(total_g);
    }

    total_g
}

#[inline]
pub fn code_row_distance_opacity(abs_distance: f32) -> f32 {
    (1.0 - 0.24 * abs_distance).clamp(0.14, 1.0)
}

pub const CODE_MAX_VISIBLE_ROWS: usize = 4;

/// Persistent slot entry tracking one lyric row through entry, active typing, upward history shifts, and top exit.
#[derive(Debug, Clone, PartialEq)]
pub struct CodeRowSlot {
    pub line_idx: usize,
    pub visual_slot: f32,
    pub target_slot: f32,
    pub opacity: f32,
    pub exiting: bool,
}

/// Persistent rolling history state for `CodeRenderer` surviving inter-line gaps, brief instrumental intervals,
/// same-track document upgrades, and interrupted transitions without clearing visible composition.
#[derive(Debug, Clone, Default)]
pub struct CodeHistoryState {
    pub track_gen: u64,
    pub doc_rev: u64,
    pub anchor_line_idx: Option<usize>,
    pub rows: Vec<CodeRowSlot>,
}

impl CodeHistoryState {
    pub fn on_track_changed(
        &mut self,
        track_gen: u64,
        doc_rev: u64,
        doc: Option<&LyricsDocument>,
        eval: &SyncEvalResult,
    ) -> bool {
        let same_track_upgrade = track_gen == self.track_gen && doc.is_some();
        self.track_gen = track_gen;
        self.doc_rev = doc_rev;
        if same_track_upgrade && let Some(d) = doc {
            let len = d.lines.len();
            self.rows
                .retain(|r| r.line_idx < len && !d.lines[r.line_idx].text.trim().is_empty());
            if self.anchor_line_idx.is_some_and(|idx| idx >= len) {
                self.anchor_line_idx = self
                    .rows
                    .iter()
                    .rev()
                    .find(|r| !r.exiting)
                    .map(|r| r.line_idx);
            }
            if self.rows.is_empty() {
                self.on_seek_or_offset(doc, eval);
            }
            return true;
        }
        self.anchor_line_idx = None;
        self.rows.clear();
        false
    }

    pub fn seed_at(&mut self, doc: &LyricsDocument, anchor_idx: usize) {
        self.rows.clear();
        if anchor_idx >= doc.lines.len() {
            self.anchor_line_idx = None;
            return;
        }
        let mut indices = Vec::with_capacity(CODE_MAX_VISIBLE_ROWS);
        for idx in (0..=anchor_idx).rev() {
            if !doc.lines[idx].text.trim().is_empty() {
                indices.push(idx);
                if indices.len() >= CODE_MAX_VISIBLE_ROWS {
                    break;
                }
            }
        }
        indices.reverse();
        let n = indices.len();
        for (pos, line_idx) in indices.into_iter().enumerate() {
            let slot = -((n - 1 - pos) as f32);
            self.rows.push(CodeRowSlot {
                line_idx,
                visual_slot: slot,
                target_slot: slot,
                opacity: code_row_distance_opacity(slot.abs()),
                exiting: false,
            });
        }
        self.anchor_line_idx = self.rows.last().map(|r| r.line_idx);
    }

    pub fn on_seek_or_offset(&mut self, doc: Option<&LyricsDocument>, eval: &SyncEvalResult) {
        let Some(d) = doc else {
            self.rows.clear();
            self.anchor_line_idx = None;
            return;
        };
        if d.instrumental || d.lines.is_empty() {
            return;
        }
        let target = eval
            .frame
            .as_ref()
            .and_then(|f| f.primary_line_index.or(f.previous_line_index))
            .filter(|&i| d.lines.get(i).is_some_and(|l| !l.text.trim().is_empty()))
            .or_else(|| d.lines.iter().position(|l| !l.text.trim().is_empty()));
        if let Some(idx) = target {
            self.seed_at(d, idx);
        }
    }

    /// Advances persistent rolling history and damps visible row positions/opacities.
    /// Returns `true` while any transition animation or caret advance needs rendering.
    pub fn sync_and_tick(&mut self, dt_sec: f32, eval: &SyncEvalResult) -> bool {
        let dt = clamp_dt(dt_sec);
        let Some(doc) = eval.doc.as_ref() else {
            return false;
        };
        if doc.instrumental || doc.lines.is_empty() {
            return false;
        }

        let cur_primary = eval
            .frame
            .as_ref()
            .and_then(|f| f.primary_line_index)
            .filter(|&i| doc.lines.get(i).is_some_and(|l| !l.text.trim().is_empty()));

        if self.rows.is_empty() {
            self.track_gen = eval.track_generation;
            self.doc_rev = eval.doc_revision;
            if let Some(seed_idx) = cur_primary
                .or_else(|| eval.frame.as_ref().and_then(|f| f.previous_line_index))
                .filter(|&i| doc.lines.get(i).is_some_and(|l| !l.text.trim().is_empty()))
                .or_else(|| doc.lines.iter().position(|l| !l.text.trim().is_empty()))
            {
                self.seed_at(doc, seed_idx);
            }
        } else if let Some(pi) = cur_primary
            && Some(pi) != self.anchor_line_idx
        {
            match self.anchor_line_idx {
                None => self.seed_at(doc, pi),
                Some(prev) => {
                    let non_empty_between = if pi > prev {
                        doc.lines[prev + 1..=pi]
                            .iter()
                            .filter(|l| !l.text.trim().is_empty())
                            .count()
                    } else {
                        usize::MAX
                    };
                    if pi < prev || non_empty_between > CODE_MAX_VISIBLE_ROWS {
                        self.seed_at(doc, pi);
                    } else {
                        for row in &mut self.rows {
                            row.target_slot -= 1.0;
                            if row.target_slot <= -((CODE_MAX_VISIBLE_ROWS as f32) - 0.5) {
                                row.exiting = true;
                            }
                        }
                        // Keep at most one temporary outgoing row so rapid interrupts remain bounded <= 5 rows.
                        let mut exiting_count = self.rows.iter().filter(|r| r.exiting).count();
                        if exiting_count > 1 {
                            self.rows.retain(|r| {
                                if r.exiting && exiting_count > 1 {
                                    exiting_count -= 1;
                                    false
                                } else {
                                    true
                                }
                            });
                        }
                        self.rows.push(CodeRowSlot {
                            line_idx: pi,
                            visual_slot: 0.72,
                            target_slot: 0.0,
                            opacity: 0.08,
                            exiting: false,
                        });
                        self.anchor_line_idx = Some(pi);
                    }
                }
            }
        }

        let mut moving = false;
        for row in &mut self.rows {
            row.visual_slot = exp_damp(row.visual_slot, row.target_slot, CODE_SCROLL_TAU_SEC, dt);
            let target_op = if row.exiting {
                0.0
            } else {
                code_row_distance_opacity(row.target_slot.abs())
            };
            row.opacity = exp_damp(row.opacity, target_op, CODE_SCROLL_TAU_SEC, dt);
            if (row.visual_slot - row.target_slot).abs() > 0.004
                || (row.opacity - target_op).abs() > 0.008
            {
                moving = true;
            }
        }

        self.rows.retain(|r| {
            !(r.exiting && r.opacity <= 0.015 && (r.visual_slot - r.target_slot).abs() < 0.05)
        });

        moving
    }
}

#[cfg(windows)]
pub mod gpu {
    use super::*;
    use crate::style_renderer::gpu::{PrepareContext, RenderFrameContext, StyleRenderer};
    use crate::typography::dwrite_engine::CachedTextLayout;
    use crate::typography::{FontFamilyKind, TypographyFormatSpec, TypographyLayoutKey};
    use std::sync::Arc;
    use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_COLOR_F};
    use windows::Win32::Graphics::Direct2D::{D2D1_ROUNDED_RECT, ID2D1Brush};
    use windows::core::Interface;

    struct PreparedCodeRow {
        row_offset: f32,
        opacity: f32,
        formatted: Arc<FormattedCodeLine>,
        layout: Arc<CachedTextLayout>,
        revealed_graphemes: usize,
        is_active: bool,
    }

    /// Code fullscreen renderer backed by cached formatted lines & cached monospace DirectWrite layouts.
    pub struct CodeRenderer {
        history: CodeHistoryState,
        caret_clock_sec: f32,
        formatted_cache: HashMap<(u64, usize, bool), Arc<FormattedCodeLine>>,
        prepared_rows: Vec<PreparedCodeRow>,
        font_size_dip: f32,
    }

    impl Default for CodeRenderer {
        fn default() -> Self {
            Self {
                history: CodeHistoryState::default(),
                caret_clock_sec: 0.0,
                formatted_cache: HashMap::new(),
                prepared_rows: Vec::with_capacity(6),
                font_size_dip: 24.0,
            }
        }
    }

    impl CodeRenderer {
        fn get_or_format(
            &mut self,
            line_idx: usize,
            raw_text: &str,
            is_rtl: bool,
            is_active: bool,
        ) -> Arc<FormattedCodeLine> {
            let key = (
                self.history.track_gen ^ self.history.doc_rev.rotate_left(17),
                line_idx,
                is_active,
            );
            if let Some(hit) = self.formatted_cache.get(&key) {
                return hit.clone();
            }
            if self.formatted_cache.len() >= MAX_FORMATTED_CACHE {
                self.formatted_cache.clear();
            }
            let row = FormattedCodeLine::format_row(raw_text, is_rtl, is_active, line_idx);
            let built = Arc::new(row);
            self.formatted_cache.insert(key, built.clone());
            built
        }
    }

    impl StyleRenderer for CodeRenderer {
        fn style_id(&self) -> LyricsRenderStyle {
            LyricsRenderStyle::Code
        }

        fn requires_opaque_fullscreen(&self) -> bool {
            true
        }

        fn is_fullscreen_layout(&self) -> bool {
            true
        }

        fn clear_color(&self) -> D2D1_COLOR_F {
            D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            }
        }

        fn on_track_changed(
            &mut self,
            track_gen: u64,
            doc_rev: u64,
            doc: Option<&LyricsDocument>,
            _meta: Option<&TrackHeaderInfo>,
        ) {
            let dummy_eval = SyncEvalResult {
                track_generation: track_gen,
                doc_revision: doc_rev,
                ..Default::default()
            };
            let preserved = self
                .history
                .on_track_changed(track_gen, doc_rev, doc, &dummy_eval);
            self.formatted_cache.clear();
            if !preserved {
                self.prepared_rows.clear();
            }
        }

        fn on_seek_or_offset(&mut self, eval: &SyncEvalResult) {
            self.history.on_seek_or_offset(eval.doc.as_deref(), eval);
            self.caret_clock_sec = 0.0;
        }

        fn tick(&mut self, dt_sec: f32, eval: &SyncEvalResult) -> bool {
            let dt = clamp_dt(dt_sec);
            let scroll_settling = self.history.sync_and_tick(dt, eval);

            if eval.is_advancing {
                self.caret_clock_sec = (self.caret_clock_sec + dt) % 0.55;
            }

            scroll_settling || eval.is_advancing
        }

        fn prepare_gpu(&mut self, ctx: &mut PrepareContext<'_>, eval: &SyncEvalResult) -> bool {
            self.prepared_rows.clear();
            let vw = ctx.viewport_dip.0.max(480.0);
            let vh = ctx.viewport_dip.1.max(320.0);
            self.font_size_dip = (vh / 30.0).clamp(18.0, 44.0);
            let max_w_dip = (vw * 0.84).max(240.0);
            let max_h_dip = (self.font_size_dip * 6.0).min(vh * 0.35);

            let Some(doc) = eval.doc.as_ref() else {
                return false;
            };
            if doc.instrumental || doc.lines.is_empty() {
                let instr = self.get_or_format(0, "Instrumental", false, true);
                let fmt = TypographyFormatSpec::new(
                    FontFamilyKind::Monospace,
                    None,
                    self.font_size_dip,
                    600,
                    false,
                    true,
                );
                let key = TypographyLayoutKey::new(
                    instr.full_text.clone(),
                    fmt,
                    max_w_dip,
                    max_h_dip,
                    ctx.dpi,
                    false,
                    &[],
                );
                if let Some(layout) = ctx.services.typography.get_or_build_layout(key) {
                    let rg = instr.indexed_payload.grapheme_count();
                    self.prepared_rows.push(PreparedCodeRow {
                        row_offset: 0.0,
                        opacity: 1.0,
                        formatted: instr,
                        layout,
                        revealed_graphemes: rg,
                        is_active: true,
                    });
                }
                return false;
            }

            if self.history.rows.is_empty() {
                self.history.sync_and_tick(0.016, eval);
            }

            let sync_q = eval
                .frame
                .as_ref()
                .map_or(doc.sync_quality, |f| f.sync_quality);
            let rows_snapshot = self.history.rows.clone();

            for slot in rows_snapshot {
                let Some(line) = doc.lines.get(slot.line_idx) else {
                    continue;
                };
                if line.text.trim().is_empty() {
                    continue;
                }
                let is_active = !slot.exiting && slot.target_slot == 0.0;
                let formatted =
                    self.get_or_format(slot.line_idx, &line.text, line.is_rtl(), is_active);
                let slot_dist = (-slot.target_slot).clamp(0.0, 3.5);
                let fmt = TypographyFormatSpec::new(
                    FontFamilyKind::Monospace,
                    None,
                    self.font_size_dip * (1.0 - 0.12 * slot_dist),
                    600,
                    false,
                    true,
                );
                let key = TypographyLayoutKey::new(
                    formatted.full_text.clone(),
                    fmt,
                    max_w_dip,
                    max_h_dip,
                    ctx.dpi,
                    line.is_rtl(),
                    &[],
                );
                let Some(layout) = ctx.services.typography.get_or_build_layout(key) else {
                    continue;
                };
                let revealed_graphemes = if is_active {
                    let act = eval.frame.as_ref().and_then(|f| {
                        f.active_lines
                            .iter()
                            .find(|a| a.line_index == slot.line_idx)
                    });
                    compute_code_revealed_graphemes(
                        line,
                        &formatted.indexed_payload,
                        sync_q,
                        eval.effective_position_ms,
                        act,
                    )
                } else {
                    formatted.indexed_payload.grapheme_count()
                };
                self.prepared_rows.push(PreparedCodeRow {
                    row_offset: slot.visual_slot,
                    opacity: slot.opacity,
                    formatted,
                    layout,
                    revealed_graphemes,
                    is_active,
                });
            }
            false
        }

        fn render(&mut self, frame: &mut RenderFrameContext<'_>, eval: &SyncEvalResult) {
            let center_y = frame.viewport_dip.1 * CODE_CENTER_Y_RATIO;
            let row_pitch = self.font_size_dip * CODE_ROW_PITCH_MULT;

            // SAFETY: Valid D2D target & device context within active BeginDraw.
            unsafe {
                if !crate::coordinator::COVER_ART_BACKDROP_ACTIVE
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    frame.d2d_rt.Clear(Some(&self.clear_color()));
                }

                for row in &self.prepared_rows {
                    let bounds = row.layout.overall_bounds;
                    let left_x = (frame.viewport_dip.0 - bounds.width) * 0.5 - bounds.left;
                    let y = center_y + row.row_offset * row_pitch - bounds.height * 0.5;
                    let Ok(kw_b) = frame.d2d_dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 1.0,
                            g: 0.32,
                            b: 0.16,
                            a: row.opacity,
                        },
                        None,
                    ) else {
                        continue;
                    };
                    let Ok(str_b) = frame.d2d_dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 0.98,
                            g: 0.93,
                            b: 0.83,
                            a: row.opacity,
                        },
                        None,
                    ) else {
                        continue;
                    };
                    let Ok(punct_b) = frame.d2d_dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 0.85,
                            g: 0.95,
                            b: 0.18,
                            a: row.opacity,
                        },
                        None,
                    ) else {
                        continue;
                    };
                    let Ok(trans_b) = frame.d2d_dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 0.0,
                        },
                        None,
                    ) else {
                        continue;
                    };
                    let (Ok(kw_brush), Ok(str_brush), Ok(punct_brush), Ok(trans_brush)) = (
                        kw_b.cast::<ID2D1Brush>(),
                        str_b.cast::<ID2D1Brush>(),
                        punct_b.cast::<ID2D1Brush>(),
                        trans_b.cast::<ID2D1Brush>(),
                    ) else {
                        continue;
                    };

                    let revealed_u16 = row
                        .formatted
                        .indexed_payload
                        .utf16_end_for_prefix(row.revealed_graphemes);
                    let unrevealed_start = row.formatted.payload_u16_start + revealed_u16;
                    let unrevealed_len = row.formatted.payload_u16_len.saturating_sub(revealed_u16);

                    if !row.is_active {
                        if row.formatted.is_comment {
                            row.layout
                                .draw_isolated(frame.d2d_rt, (left_x, y), &kw_brush, &[]);
                        } else {
                            let first = row
                                .formatted
                                .full_text
                                .split(['.', '('])
                                .next()
                                .unwrap_or_default()
                                .encode_utf16()
                                .count() as u32;
                            kw_b.SetColor(&D2D1_COLOR_F {
                                r: 1.0,
                                g: 0.65,
                                b: 0.04,
                                a: row.opacity,
                            });
                            row.layout.draw_isolated(
                                frame.d2d_rt,
                                (left_x, y),
                                &punct_brush,
                                &[(0, first, &kw_brush)],
                            );
                        }
                        continue;
                    }
                    let overrides = [
                        (0, row.formatted.payload_u16_start, &kw_brush),
                        (unrevealed_start, unrevealed_len, &trans_brush),
                    ];
                    row.layout
                        .draw_isolated(frame.d2d_rt, (left_x, y), &str_brush, &overrides);

                    // Caret respects paused state (steady solid) & pulses smoothly when playing.
                    let caret_alpha = if eval.is_advancing {
                        let phase = std::f32::consts::PI * self.caret_clock_sec / 0.55;
                        0.60 + 0.40 * phase.sin().powi(2)
                    } else {
                        0.85
                    };
                    let (cx, ctop, ch) = row.layout.caret_metrics_at(unrevealed_start, false);
                    let caret_w = (self.font_size_dip * CODE_CARET_WIDTH_EM).max(6.0);
                    let caret_h = (self.font_size_dip * CODE_CARET_HEIGHT_EM).max(ch);
                    if let Ok(caret_b) = frame.d2d_dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 1.0,
                            g: 0.68,
                            b: 0.07,
                            a: caret_alpha * row.opacity,
                        },
                        None,
                    ) {
                        let rr = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: left_x + cx + 1.0,
                                top: y + ctop,
                                right: left_x + cx + 1.0 + caret_w,
                                bottom: y + ctop + caret_h,
                            },
                            radiusX: 2.0,
                            radiusY: 2.0,
                        };
                        frame.d2d_rt.FillRoundedRectangle(&rr, &caret_b);
                    }
                }
            }
        }

        fn invalidate_dpi(&mut self, _new_dpi: f32, _viewport_dip: (f32, f32)) {
            self.prepared_rows.clear();
        }

        fn release_gpu_resources(&mut self) {
            self.prepared_rows.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LyricToken, TimingProvenance, VocalAgent};

    #[test]
    fn code_formats_history_without_changing_active_timing() {
        let long_line = "This is an extraordinarily long lyrical sentence intended to verify viewport wrapping without horizontal overflow or crash during formatting";
        let long_fmt = FormattedCodeLine::format_row(long_line, false, false, 0);
        assert!(long_fmt.full_text.contains('.'));
        assert!(!long_fmt.full_text.is_empty());

        let row = |idx, active| FormattedCodeLine::format_row("One Two Three", false, active, idx);
        assert_eq!(
            FormattedCodeLine::format_row("One, (two!)", false, false, 0).full_text,
            "one.two"
        );
        assert_eq!(row(0, false).full_text, "one.two.three");
        assert_eq!(row(1, false).full_text, "one(two, three);");
        assert_eq!(row(2, true).full_text, "// one two three");
        assert_eq!(row(1, true).full_text, "one two three");
    }

    #[test]
    fn code_typewriter_respects_zero_full_and_zwj_grapheme_boundaries() {
        let text = "Hi 👍🏽 👨‍👩‍👧‍👦 தமிழ்";
        let line = LyricLine {
            start_ms: 1000,
            end_ms: Some(5000),
            text: text.to_string(),
            transliteration: None,
            translation: None,
            agent: VocalAgent::Main,
            is_background: false,
            tokens: Vec::new(),
            tokens_provenance: TimingProvenance::GenuineProvider,
        };
        let fmt = FormattedCodeLine::format_row(text, false, true, 0);
        assert_eq!(fmt.full_text, text.to_ascii_lowercase());
        let total_g = fmt.indexed_payload.grapheme_count();
        assert_eq!(
            compute_code_revealed_graphemes(
                &line,
                &fmt.indexed_payload,
                SyncQuality::Line,
                999,
                None
            ),
            0
        );
        assert_eq!(
            compute_code_revealed_graphemes(
                &line,
                &fmt.indexed_payload,
                SyncQuality::Line,
                5000,
                None
            ),
            total_g
        );

        // Every intermediate reveal count must land on exact scalar/UTF-16 grapheme boundary.
        for g in 0..=total_g {
            let u16_end = fmt.indexed_payload.utf16_end_for_prefix(g);
            let b_end = fmt.indexed_payload.byte_end_for_prefix(g);
            assert!(text.is_char_boundary(b_end));
            assert_eq!(text[..b_end].encode_utf16().count() as u32, u16_end);
        }
    }

    #[test]
    fn code_word_synced_progression_and_opacity_bounds() {
        let line = LyricLine {
            start_ms: 0,
            end_ms: Some(2000),
            text: "one two".to_string(),
            transliteration: None,
            translation: None,
            agent: VocalAgent::Main,
            is_background: false,
            tokens: vec![
                LyricToken {
                    start_ms: 0,
                    end_ms: Some(1000),
                    text: "one".to_string(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 1000,
                    end_ms: Some(2000),
                    text: "two".to_string(),
                    is_background: false,
                    is_syllable: false,
                },
            ],
            tokens_provenance: TimingProvenance::GenuineProvider,
        };
        let fmt = FormattedCodeLine::format_row(&line.text, false, true, 0);
        let mid = compute_code_revealed_graphemes(
            &line,
            &fmt.indexed_payload,
            SyncQuality::Word,
            1500,
            None,
        );
        assert!(mid >= 4 && mid < fmt.indexed_payload.grapheme_count());
        assert!((code_row_distance_opacity(0.0) - 1.0).abs() < 1e-5);
        assert!((code_row_distance_opacity(10.0) - 0.14).abs() < 1e-5);
    }

    #[test]
    fn code_rolling_history_never_blanks_across_55_transitions_gaps_upgrades_and_repeats() {
        use crate::model::{InstrumentalInterval, LyricsFormat};
        use crate::sync::SyncEngine;
        use std::sync::Arc;

        let mut lines = Vec::with_capacity(60);
        for i in 0..60 {
            let start = (i as u64) * 2000 + 200; // Intentional 200ms inter-line gaps between lines!
            let text = if (10..=13).contains(&i) {
                "Repeated hook line".to_string()
            } else {
                format!("Line {i} continuous lyric phrase here")
            };
            lines.push(LyricLine {
                start_ms: start,
                end_ms: Some(start + 1700),
                text,
                transliteration: None,
                translation: None,
                agent: VocalAgent::Main,
                is_background: false,
                tokens: Vec::new(),
                tokens_provenance: TimingProvenance::GenuineProvider,
            });
        }
        let doc = Arc::new(LyricsDocument {
            provider_id: "test".into(),
            format: LyricsFormat::EnhancedLrc,
            sync_quality: SyncQuality::Line,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 1.0,
            matched_title: None,
            matched_artist: None,
            matched_duration_ms: None,
            attribution: None,
            instrumental: false,
            instrumental_intervals: vec![InstrumentalInterval {
                start_ms: 49_950,
                end_ms: 52_000,
            }],
            lines,
        });

        let mut engine = SyncEngine::new();
        engine.set_document(Some(doc.clone()));
        let mut hist = CodeHistoryState::default();

        // Advance sequentially across 58 transitions AND inter-line gaps (1900ms, 1950ms = primary_line_index None!)
        for i in 0..56usize {
            for sample_ms in [i as u64 * 2000 + 350, i as u64 * 2000 + 1950] {
                let eval = SyncEvalResult {
                    track_generation: 7,
                    doc_revision: 1,
                    doc: Some(doc.clone()),
                    frame: Some(engine.query(sample_ms)),
                    is_advancing: true,
                    ..Default::default()
                };
                hist.sync_and_tick(0.016, &eval);
                assert!(
                    !hist.rows.is_empty(),
                    "history vanished at i={i} pos={sample_ms}"
                );
                let active_count = hist
                    .rows
                    .iter()
                    .filter(|r| !r.exiting && r.target_slot == 0.0)
                    .count();
                assert_eq!(active_count, 1);
                assert!(hist.rows.len() <= 5, "bounded exiting slots violated");
                if i > 0 {
                    assert_eq!(hist.anchor_line_idx, Some(i));
                }
            }
        }

        // Brief instrumental gap around 50,500ms keeps rolling composition visible instead of clearing.
        let instr_eval = SyncEvalResult {
            track_generation: 7,
            doc_revision: 1,
            doc: Some(doc.clone()),
            frame: Some(engine.query(50_500)),
            is_advancing: true,
            ..Default::default()
        };
        hist.sync_and_tick(0.016, &instr_eval);
        assert_eq!(hist.rows.iter().filter(|r| !r.exiting).count(), 4);

        // Same-track provider upgrade (doc_rev 1 -> 2) preserves visible composition & anchor without reset.
        let upgraded = hist.on_track_changed(7, 2, Some(&doc), &instr_eval);
        assert!(upgraded);
        assert_eq!(hist.rows.iter().filter(|r| !r.exiting).count(), 4);

        // Interrupted rapid transition & seek forward/backward maintain valid settled rows.
        for pos in [114_500u64, 116_300, 118_250, 20_500] {
            let ev = SyncEvalResult {
                track_generation: 7,
                doc_revision: 2,
                doc: Some(doc.clone()),
                frame: Some(engine.query(pos)),
                is_advancing: true,
                ..Default::default()
            };
            if pos == 20_500 {
                hist.on_seek_or_offset(Some(&doc), &ev);
            } else {
                hist.sync_and_tick(0.008, &ev);
            }
            assert!(!hist.rows.is_empty());
        }
        assert_eq!(hist.anchor_line_idx, Some(10));
    }
}
