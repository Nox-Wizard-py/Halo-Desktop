//! Shared Mirage `StyleRenderer` contract, shaping-preserving progressive highlight helpers,
//! and Substage 3A `ClassicEnhancedRenderer`.

use std::sync::Arc;

use crate::animation::{clamp_dt, exp_damp};
use crate::coordinator::{SyncEvalResult, TrackHeaderInfo};
use crate::model::{LyricLine, LyricsDocument, SyncQuality, TimingProvenance, VocalAgent};
use crate::overlay::{
    LyricsRenderStyle, OverlayContent, OverlaySourceState, OverlayViewLine, build_overlay_view,
};
use crate::sync::ActiveLineState;
use crate::typography::{RectF, align_tokens_to_graphemes};

/// Internal diagnostic selection preserving public `LyricsRenderStyle` IDs (`0..=6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum MirageStyleSelection {
    #[default]
    ClassicDiscrete = 0,
    ClassicEnhanced = 1,
    Code = 4,
    NativeDesign = 5,
    NativeNotifs = 6,
    Constellation = 7,
}

impl MirageStyleSelection {
    pub const fn from_diagnostic_args(style_id: i32, classic_enhanced: bool) -> Option<Self> {
        match style_id {
            0 => Some(if classic_enhanced {
                Self::ClassicEnhanced
            } else {
                Self::ClassicDiscrete
            }),
            1 => Some(Self::Constellation),
            4 => Some(Self::Code),
            5 => Some(Self::NativeDesign),
            6 => Some(Self::NativeNotifs),
            _ => None,
        }
    }

    pub fn from_env_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "classic" | "classic-v01" => Some(Self::ClassicDiscrete),
            "classic-enhanced" | "enhanced" => Some(Self::ClassicEnhanced),
            "constellation" => Some(Self::Constellation),
            "code" => Some(Self::Code),
            "native-design" | "nativedesign" => Some(Self::NativeDesign),
            "native-notifs" | "nativenotifs" => Some(Self::NativeNotifs),
            _ => None,
        }
    }

    pub const fn style_id(self) -> LyricsRenderStyle {
        match self {
            Self::ClassicDiscrete | Self::ClassicEnhanced => LyricsRenderStyle::Classic,
            Self::Constellation => LyricsRenderStyle::Constellation,
            Self::Code => LyricsRenderStyle::Code,
            Self::NativeDesign => LyricsRenderStyle::NativeDesign,
            Self::NativeNotifs => LyricsRenderStyle::NativeNotifs,
        }
    }

    pub const fn is_classic_enhanced(self) -> bool {
        matches!(self, Self::ClassicEnhanced)
    }

    pub const fn uses_mirage_pipeline(self) -> bool {
        !matches!(self, Self::ClassicDiscrete)
    }
}

/// Computes progressive clipping rectangles across multi-rect DirectWrite `HitTestTextRange` boxes
/// without splitting shaping runs or breaking wrapped / bidirectional text.
pub fn compute_clip_rects_for_progress(rects: &[RectF], progress: f32, is_rtl: bool) -> Vec<RectF> {
    let p = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if p <= 0.0005 || rects.is_empty() {
        return Vec::new();
    }
    if p >= 0.9995 {
        return rects
            .iter()
            .copied()
            .filter(|r| r.width > 0.0 && r.height > 0.0)
            .collect();
    }

    let total_w: f32 = rects
        .iter()
        .map(|r| {
            if r.width.is_finite() && r.width > 0.0 {
                r.width
            } else {
                0.0
            }
        })
        .sum();
    if total_w <= 0.001 {
        return Vec::new();
    }

    let mut remaining_w = total_w * p;
    let mut out = Vec::with_capacity(rects.len());
    for &r in rects {
        if r.width <= 0.0 || r.height <= 0.0 || remaining_w <= 0.0005 {
            break;
        }
        let take_w = remaining_w.min(r.width);
        let left = if is_rtl {
            r.left + (r.width - take_w)
        } else {
            r.left
        };
        out.push(RectF {
            left,
            top: r.top,
            width: take_w,
            height: r.height,
        });
        remaining_w -= take_w;
    }
    out
}

/// Renderer-independent highlight summary preserving genuine vs inferred vs line-only provenance.
#[derive(Debug, Clone, PartialEq)]
pub struct LineHighlightPlan {
    pub uses_word_tokens: bool,
    pub timing_inferred: bool,
    pub full_line_lit: bool,
    pub token_progresses: Vec<f32>,
}

/// Computes per-token progression without synthesizing fake word timing for line-only sources.
pub fn compute_line_highlight_plan(
    line: &LyricLine,
    sync_quality: SyncQuality,
    provenance: TimingProvenance,
    active_state: Option<&ActiveLineState>,
) -> LineHighlightPlan {
    let has_tokens = !line.tokens.is_empty()
        && matches!(sync_quality, SyncQuality::Word | SyncQuality::Syllable);
    let timing_inferred = matches!(
        provenance,
        TimingProvenance::InferredFromLine
            | TimingProvenance::Interpolated
            | TimingProvenance::Mixed
    );

    if !has_tokens {
        return LineHighlightPlan {
            uses_word_tokens: false,
            timing_inferred,
            full_line_lit: active_state.is_some()
                && matches!(
                    sync_quality,
                    SyncQuality::Line | SyncQuality::Word | SyncQuality::Syllable
                ),
            token_progresses: Vec::new(),
        };
    }

    let mut token_progresses = vec![0.0f32; line.tokens.len()];
    if let Some(st) = active_state {
        if let Some(tok) = &st.active_token {
            for (idx, p) in token_progresses.iter_mut().enumerate() {
                if idx < tok.token_index {
                    *p = 1.0;
                } else if idx == tok.token_index {
                    *p = (tok.progress as f32).clamp(0.0, 1.0);
                }
            }
        } else if st.line_progress >= 0.999 {
            token_progresses.fill(1.0);
        }
    }

    LineHighlightPlan {
        uses_word_tokens: true,
        timing_inferred,
        full_line_lit: false,
        token_progresses,
    }
}

/// Complete whole-word reveal unit used by Native Design and Native Notifs.
///
/// Aggregates syllable tokens and attached punctuation into full word spans in the
/// pre-computed shaped layout so words appear as intact units with zero horizontal clipping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordRevealUnit {
    pub start_ms: u64,
    pub end_ms: Option<u64>,
    pub byte_start: usize,
    pub byte_end: usize,
    pub grapheme_start: usize,
    pub grapheme_end: usize,
    pub utf16_start: u32,
    pub utf16_len: u32,
}

/// Builds complete-word reveal units from word or syllable tokens without disturbing shaping.
pub fn build_word_reveal_units(line: &LyricLine) -> Vec<WordRevealUnit> {
    if line.tokens.is_empty() {
        return Vec::new();
    }
    let (canonical, indexed, aligned) = align_tokens_to_graphemes(line);
    if canonical.is_empty() || aligned.is_empty() {
        return Vec::new();
    }

    let extend_start = |limit_b: usize, b_start: usize| -> usize {
        let mut s = b_start;
        for (idx, ch) in canonical[limit_b..b_start].char_indices().rev() {
            if ch.is_whitespace() {
                s = limit_b + idx + ch.len_utf8();
                break;
            }
            s = limit_b;
        }
        s
    };
    let extend_end = |b_end: usize, limit_b: usize| -> usize {
        for (idx, ch) in canonical[b_end..limit_b].char_indices() {
            if ch.is_whitespace() {
                return b_end + idx;
            }
        }
        limit_b
    };

    let mut units: Vec<WordRevealUnit> = Vec::with_capacity(aligned.len());
    let mut prev_was_syllable = false;
    for (idx, (tok, span)) in line.tokens.iter().zip(aligned.iter()).enumerate() {
        if tok.text.trim().is_empty() && span.utf16_len == 0 {
            continue;
        }
        let prev_limit = units.last().map_or(0, |u| u.byte_end);
        let next_limit = aligned
            .get(idx + 1)
            .map_or(canonical.len(), |n| n.byte_start);
        // Strip token-internal whitespace so trailing spaces from providers like LyricsPlus/TTML stay in `between`.
        let mut raw_start = span.byte_start.max(prev_limit);
        let mut raw_end = span.byte_end.max(raw_start);
        while let Some(ch) = canonical[raw_start..raw_end].chars().next() {
            if !ch.is_whitespace() {
                break;
            }
            raw_start += ch.len_utf8();
        }
        while let Some(ch) = canonical[raw_start..raw_end].chars().next_back() {
            if !ch.is_whitespace() {
                break;
            }
            raw_end -= ch.len_utf8();
        }
        if raw_end <= raw_start {
            continue;
        }
        let b_start = extend_start(prev_limit, raw_start);
        let b_end = extend_end(raw_end, next_limit.max(raw_end));
        if b_end <= b_start {
            continue;
        }

        let is_attached_punct = !canonical[b_start..b_end]
            .chars()
            .any(|c| c.is_alphanumeric());
        let same_word = if let Some(prev) = units.last() {
            let between = &canonical[prev.byte_end..b_start];
            !between.chars().any(char::is_whitespace)
                && (tok.is_syllable || prev_was_syllable || is_attached_punct)
        } else {
            false
        };

        if same_word && let Some(prev) = units.last_mut() {
            prev.byte_end = prev.byte_end.max(b_end);
            prev.end_ms = match (prev.end_ms, tok.end_ms) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let (g_start, g_end) = indexed.grapheme_range_for_bytes(prev.byte_start, prev.byte_end);
            let (u16_start, u16_len) = indexed.utf16_range_for_slice(g_start, g_end);
            prev.grapheme_start = g_start;
            prev.grapheme_end = g_end;
            prev.utf16_start = u16_start;
            prev.utf16_len = u16_len;
            prev_was_syllable |= tok.is_syllable;
        } else {
            let (g_start, g_end) = indexed.grapheme_range_for_bytes(b_start, b_end);
            let (u16_start, u16_len) = indexed.utf16_range_for_slice(g_start, g_end);
            if u16_len == 0 {
                continue;
            }
            units.push(WordRevealUnit {
                start_ms: tok.start_ms,
                end_ms: tok.end_ms,
                byte_start: b_start,
                byte_end: b_end,
                grapheme_start: g_start,
                grapheme_end: g_end,
                utf16_start: u16_start,
                utf16_len: u16_len,
            });
            prev_was_syllable = tok.is_syllable;
        }
    }
    units
}

/// Evaluates whether each `WordRevealUnit` is active at `pos_ms` (complete-word activation only).
pub fn active_word_reveal_mask(units: &[WordRevealUnit], pos_ms: u64) -> Vec<bool> {
    units.iter().map(|u| pos_ms >= u.start_ms).collect()
}

/// Evaluates normalized token progression at `(track, pos_ms)` cleanly without floating drift.
pub fn eval_token_progress(start_ms: u64, end_ms: Option<u64>, pos_ms: u64) -> f32 {
    if pos_ms < start_ms {
        return 0.0;
    }
    let eff_end = end_ms
        .filter(|&e| e > start_ms)
        .unwrap_or_else(|| start_ms.saturating_add(400));
    if pos_ms >= eff_end {
        return 1.0;
    }
    let span = (eff_end - start_ms).max(20) as f32;
    ((pos_ms - start_ms) as f32 / span).clamp(0.0, 1.0)
}

#[cfg(any(windows, test))]
fn classic_word(
    line: &LyricLine,
    quality: SyncQuality,
    state: Option<&ActiveLineState>,
) -> Option<usize> {
    let token = state?.active_token.as_ref()?;
    let word = line.tokens.get(token.token_index)?;
    (quality == SyncQuality::Word
        && line.tokens_provenance == TimingProvenance::GenuineProvider
        && !token.is_syllable
        && !word.is_syllable
        && !word.text.trim().is_empty())
    .then_some(token.token_index)
}

#[cfg(windows)]
pub mod gpu {
    use super::*;
    use crate::gpu_resources::WordGlowKey;
    use crate::gpu_resources::gpu_services::{
        ArtworkTextureManager, SettledCardCache, SharedGlassMaterial, TextureSpriteAtlas,
        WordGlowCache,
    };
    use crate::typography::dwrite_engine::{CachedTextLayout, TypographyEngine};
    use crate::typography::{
        FontFamilyKind, TypographyFormatSpec, TypographyLayoutKey, align_tokens_to_graphemes,
    };
    use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_COLOR_F};
    use windows::Win32::Graphics::Direct2D::{
        D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, ID2D1Bitmap1,
        ID2D1Brush, ID2D1DeviceContext, ID2D1Factory1, ID2D1RenderTarget,
    };
    use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext};
    use windows::core::Interface;

    /// Shared Spectrum rendering services borrowed exclusively by the dedicated overlay thread.
    pub struct RenderServices<'a> {
        pub device_generation: u64,
        pub typography: &'a mut TypographyEngine,
        pub atlas: &'a mut TextureSpriteAtlas,
        pub word_glow: &'a mut WordGlowCache,
        pub settled_cards: &'a mut SettledCardCache,
        pub glass: &'a mut SharedGlassMaterial,
        pub artwork: &'a mut ArtworkTextureManager,
    }

    pub struct PrepareContext<'a> {
        pub d3d_device: &'a ID3D11Device,
        pub d3d_context: &'a ID3D11DeviceContext,
        pub d2d_factory: &'a ID2D1Factory1,
        pub d2d_dc: &'a ID2D1DeviceContext,
        pub dpi: f32,
        pub viewport_dip: (f32, f32),
        pub services: RenderServices<'a>,
    }

    pub struct RenderFrameContext<'a> {
        pub d2d_factory: &'a ID2D1Factory1,
        pub d2d_dc: &'a ID2D1DeviceContext,
        pub d2d_rt: &'a ID2D1RenderTarget,
        pub dpi: f32,
        pub viewport_dip: (f32, f32),
        pub services: RenderServices<'a>,
    }

    /// Unified Stage 3 renderer abstraction preserving shared Spectrum services.
    pub trait StyleRenderer {
        fn style_id(&self) -> LyricsRenderStyle;
        fn is_classic_enhanced(&self) -> bool {
            false
        }
        fn requires_opaque_fullscreen(&self) -> bool;
        fn is_fullscreen_layout(&self) -> bool;
        fn clear_color(&self) -> D2D1_COLOR_F;
        fn on_track_changed(
            &mut self,
            track_gen: u64,
            doc_rev: u64,
            doc: Option<&LyricsDocument>,
            meta: Option<&TrackHeaderInfo>,
        );
        fn on_seek_or_offset(&mut self, eval: &SyncEvalResult);
        fn tick(&mut self, dt_sec: f32, eval: &SyncEvalResult) -> bool;
        fn prepare_gpu(&mut self, ctx: &mut PrepareContext<'_>, eval: &SyncEvalResult) -> bool;
        fn render(&mut self, frame: &mut RenderFrameContext<'_>, eval: &SyncEvalResult);
        fn invalidate_dpi(&mut self, new_dpi: f32, viewport_dip: (f32, f32));
        fn release_gpu_resources(&mut self);
    }

    /// Shared Direct2D helper painting a `CachedTextLayout` with shaping-preserving progressive
    /// clip reveal across multi-rect wrapped or bidirectional `WordSlot`s.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_progressive_cached_layout(
        rt: &ID2D1RenderTarget,
        d2d_dc: &ID2D1DeviceContext,
        layout: &CachedTextLayout,
        origin_dip: (f32, f32),
        highlight: &LineHighlightPlan,
        base_color: D2D1_COLOR_F,
        sung_color: D2D1_COLOR_F,
        is_rtl: bool,
    ) {
        // SAFETY: Valid COM render target and device context within active BeginDraw.
        unsafe {
            let Ok(base_b) = d2d_dc.CreateSolidColorBrush(&base_color, None) else {
                return;
            };
            let Ok(sung_b) = d2d_dc.CreateSolidColorBrush(&sung_color, None) else {
                return;
            };
            let Ok(trans_b) = d2d_dc.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.0,
                },
                None,
            ) else {
                return;
            };
            let Ok(base_brush) = base_b.cast::<ID2D1Brush>() else {
                return;
            };
            let Ok(sung_brush) = sung_b.cast::<ID2D1Brush>() else {
                return;
            };
            let Ok(trans_brush) = trans_b.cast::<ID2D1Brush>() else {
                return;
            };

            if !highlight.uses_word_tokens {
                let primary = if highlight.full_line_lit {
                    &sung_brush
                } else {
                    &base_brush
                };
                layout.draw_isolated(rt, origin_dip, primary, &[]);
                return;
            }

            let mut completed_ranges: Vec<(u32, u32, &ID2D1Brush)> = Vec::new();
            let mut partial_slot: Option<(usize, f32)> = None;
            for (idx, slot) in layout.slots.iter().enumerate() {
                let p = highlight.token_progresses.get(idx).copied().unwrap_or(0.0);
                if p >= 0.999 {
                    completed_ranges.push((slot.utf16_start, slot.utf16_len, &sung_brush));
                } else if p > 0.001 && partial_slot.is_none() {
                    partial_slot = Some((idx, p));
                }
            }

            // Pass 1: Draw full line continuously (preserving all ligatures/BiDi/kerning).
            layout.draw_isolated(rt, origin_dip, &base_brush, &completed_ranges);

            // Pass 2: Paint ONLY the partially swept active token under exact HitTestTextRange clips.
            if let Some((slot_idx, progress)) = partial_slot
                && let Some(slot) = layout.slots.get(slot_idx)
            {
                let clip_rects = compute_clip_rects_for_progress(&slot.rects, progress, is_rtl);
                for cr in clip_rects {
                    let clip_box = D2D_RECT_F {
                        left: origin_dip.0 + cr.left - 0.5,
                        top: origin_dip.1 + cr.top - 1.0,
                        right: origin_dip.0 + cr.left + cr.width + 0.5,
                        bottom: origin_dip.1 + cr.top + cr.height + 1.0,
                    };
                    rt.PushAxisAlignedClip(&clip_box, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                    layout.draw_isolated(
                        rt,
                        origin_dip,
                        &trans_brush,
                        &[(slot.utf16_start, slot.utf16_len, &sung_brush)],
                    );
                    rt.PopAxisAlignedClip();
                }
            }
        }
    }

    /// Paints a pre-laid-out `CachedTextLayout` by activating complete shaped word units at their
    /// start timestamps, preserving full layout, BiDi/ligature shaping, and zero partial-word clipping.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_whole_word_cached_layout(
        rt: &ID2D1RenderTarget,
        d2d_dc: &ID2D1DeviceContext,
        layout: &CachedTextLayout,
        origin_dip: (f32, f32),
        highlight: &LineHighlightPlan,
        word_units: &[WordRevealUnit],
        pos_ms: u64,
        base_color: D2D1_COLOR_F,
        sung_color: D2D1_COLOR_F,
    ) {
        // SAFETY: Valid COM render target and device context within active BeginDraw.
        unsafe {
            let Ok(base_b) = d2d_dc.CreateSolidColorBrush(&base_color, None) else {
                return;
            };
            let Ok(sung_b) = d2d_dc.CreateSolidColorBrush(&sung_color, None) else {
                return;
            };
            let Ok(base_brush) = base_b.cast::<ID2D1Brush>() else {
                return;
            };
            let Ok(sung_brush) = sung_b.cast::<ID2D1Brush>() else {
                return;
            };

            let reveal_whole_words =
                highlight.uses_word_tokens && !highlight.timing_inferred && !word_units.is_empty();
            if !reveal_whole_words {
                let primary = if highlight.full_line_lit {
                    &sung_brush
                } else {
                    &base_brush
                };
                layout.draw_isolated(rt, origin_dip, primary, &[]);
                return;
            }

            let revealed_ranges: Vec<(u32, u32, &ID2D1Brush)> = word_units
                .iter()
                .filter(|unit| pos_ms >= unit.start_ms && unit.utf16_len > 0)
                .map(|unit| (unit.utf16_start, unit.utf16_len, &sung_brush))
                .collect();
            if base_color.a <= 0.001 && revealed_ranges.is_empty() {
                return;
            }
            let has_color_glyph = |unit: &WordRevealUnit| {
                layout
                    .indexed
                    .spans()
                    .get(unit.grapheme_start..unit.grapheme_end)
                    .is_some_and(|gs| {
                        gs.iter().any(|g| {
                            g.utf16_len >= 2 || g.byte_end.saturating_sub(g.byte_start) >= 3
                        })
                    })
            };
            let unrevealed_has_color = base_color.a <= 0.001
                && word_units
                    .iter()
                    .any(|u| pos_ms < u.start_ms && u.utf16_len > 0 && has_color_glyph(u));
            if !unrevealed_has_color {
                layout.draw_isolated(rt, origin_dip, &base_brush, &revealed_ranges);
                return;
            }

            // Suppress unrevealed COLR/emoji glyphs while keeping full-line shaping for revealed text.
            layout.draw_isolated_with_options(rt, origin_dip, &base_brush, &revealed_ranges, false);
            for unit in word_units
                .iter()
                .filter(|u| pos_ms >= u.start_ms && u.utf16_len > 0 && has_color_glyph(u))
            {
                for r in layout.hit_test_slice(unit.utf16_start, unit.utf16_len) {
                    rt.PushAxisAlignedClip(
                        &D2D_RECT_F {
                            left: origin_dip.0 + r.left - 2.0,
                            top: origin_dip.1 + r.top - 4.0,
                            right: origin_dip.0 + r.left + r.width + 2.0,
                            bottom: origin_dip.1 + r.top + r.height + 4.0,
                        },
                        D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    );
                    layout.draw_isolated_with_options(
                        rt,
                        origin_dip,
                        &base_brush,
                        &[(unit.utf16_start, unit.utf16_len, &sung_brush)],
                        true,
                    );
                    rt.PopAxisAlignedClip();
                }
            }
        }
    }

    struct PreparedSlotVisual {
        layout: Arc<CachedTextLayout>,
        highlight: LineHighlightPlan,
        glow: Option<ID2D1Bitmap1>,
        is_primary: bool,
        is_background: bool,
        is_rtl: bool,
        opacity: f32,
        y_dip: f32,
    }

    /// Fullscreen lyric focus with independently shaped overlapping vocals.
    pub struct ClassicEnhancedRenderer {
        track_gen: u64,
        doc_rev: u64,
        last_primary_idx: Option<usize>,
        active_fade: f32,
        h_pad_dip: f32,
        slots: Vec<PreparedSlotVisual>,
        header_layout: Option<Arc<CachedTextLayout>>,
    }

    impl Default for ClassicEnhancedRenderer {
        fn default() -> Self {
            Self {
                track_gen: 0,
                doc_rev: 0,
                last_primary_idx: None,
                active_fade: 1.0,
                h_pad_dip: 28.0,
                slots: Vec::with_capacity(4),
                header_layout: None,
            }
        }
    }

    impl ClassicEnhancedRenderer {
        #[allow(clippy::too_many_arguments)]
        fn build_line_slot(
            &self,
            line: &LyricLine,
            text_w_dip: f32,
            dpi: f32,
            font_size: f32,
            weight: u32,
            sync_quality: SyncQuality,
            provenance: TimingProvenance,
            active_state: Option<&ActiveLineState>,
            services: &mut RenderServices<'_>,
        ) -> Option<(Arc<CachedTextLayout>, LineHighlightPlan, bool, u32)> {
            let (mut text, indexed, aligned) = align_tokens_to_graphemes(line);
            let mut hl = compute_line_highlight_plan(line, sync_quality, provenance, active_state);
            let mut token_key = 0;
            let spans: Vec<(u32, u32)> =
                if let Some(idx) = classic_word(line, sync_quality, active_state) {
                    let span = aligned.get(idx)?;
                    let start = indexed.byte_end_for_prefix(span.grapheme_start);
                    let end = indexed.byte_end_for_prefix(span.grapheme_end);
                    text.truncate(end);
                    text.drain(..start);
                    hl.token_progresses.swap(0, idx);
                    hl.token_progresses.truncate(1);
                    token_key = idx as u32 + 1;
                    vec![(0, span.utf16_len)]
                } else {
                    aligned
                        .iter()
                        .map(|s| (s.utf16_start, s.utf16_len))
                        .collect()
                };
            let fmt = TypographyFormatSpec::new(
                FontFamilyKind::Cursive,
                Some("Edwardian Script ITC"),
                font_size,
                weight,
                true,
                true,
            );
            let is_rtl = line.is_rtl();
            let key = TypographyLayoutKey::new(text, fmt, text_w_dip, 220.0, dpi, is_rtl, &spans);
            let layout = services.typography.get_or_build_layout(key)?;
            Some((layout, hl, is_rtl, token_key))
        }
    }

    impl StyleRenderer for ClassicEnhancedRenderer {
        fn style_id(&self) -> LyricsRenderStyle {
            LyricsRenderStyle::Classic
        }

        fn is_classic_enhanced(&self) -> bool {
            true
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
            _doc: Option<&LyricsDocument>,
            _meta: Option<&TrackHeaderInfo>,
        ) {
            self.track_gen = track_gen;
            self.doc_rev = doc_rev;
            self.last_primary_idx = None;
            self.active_fade = 1.0;
            self.slots.clear();
            self.header_layout = None;
        }

        fn on_seek_or_offset(&mut self, eval: &SyncEvalResult) {
            self.last_primary_idx = eval.frame.as_ref().and_then(|f| f.primary_line_index);
            self.active_fade = 1.0;
        }

        fn tick(&mut self, dt_sec: f32, eval: &SyncEvalResult) -> bool {
            let dt = clamp_dt(dt_sec);
            let cur_primary = eval.frame.as_ref().and_then(|f| f.primary_line_index);
            if cur_primary != self.last_primary_idx {
                self.last_primary_idx = cur_primary;
                self.active_fade = 0.35;
            }
            self.active_fade = exp_damp(self.active_fade, 1.0, 0.08, dt);

            let settling = (1.0 - self.active_fade).abs() > 0.01;
            settling
                || (eval.is_advancing
                    && eval
                        .frame
                        .as_ref()
                        .is_some_and(|f| f.primary_line_index.is_some()))
        }

        fn prepare_gpu(&mut self, ctx: &mut PrepareContext<'_>, eval: &SyncEvalResult) -> bool {
            self.slots.clear();
            self.header_layout = None;
            let mut rebound_target = false;
            let _ = ctx.services.atlas.ensure_ready(
                ctx.d3d_device,
                ctx.d3d_context,
                ctx.d2d_dc,
                ctx.services.device_generation,
                ctx.dpi,
            );

            let text_w_dip = (ctx.viewport_dip.0 - self.h_pad_dip * 2.0).max(1.0);
            let mut cursor_y = 0.0;

            let (doc_opt, frame_opt) = (eval.doc.as_ref(), eval.frame.as_ref());
            if let (Some(doc), Some(frame)) = (doc_opt, frame_opt) {
                if doc.instrumental || frame.in_instrumental {
                    let line = LyricLine {
                        start_ms: 0,
                        end_ms: None,
                        text: "\u{266A}  Instrumental".to_string(),
                        transliteration: None,
                        translation: None,
                        agent: VocalAgent::Main,
                        is_background: false,
                        tokens: Vec::new(),
                        tokens_provenance: TimingProvenance::Untimed,
                    };
                    if let Some((layout, hl, is_rtl, _)) = self.build_line_slot(
                        &line,
                        text_w_dip,
                        ctx.dpi,
                        19.0,
                        600,
                        SyncQuality::Line,
                        TimingProvenance::Untimed,
                        None,
                        &mut ctx.services,
                    ) {
                        let h = layout.overall_bounds.height.max(26.0);
                        self.slots.push(PreparedSlotVisual {
                            layout,
                            highlight: hl,
                            glow: None,
                            is_primary: true,
                            is_background: false,
                            is_rtl,
                            opacity: self.active_fade,
                            y_dip: cursor_y,
                        });
                        cursor_y += h + 6.0;
                    }
                } else if !doc.lines.is_empty() {
                    if let Some(pi) = frame.primary_line_index
                        && let Some(line) = doc.lines.get(pi)
                        && let Some((layout, hl, is_rtl, token_key)) = self.build_line_slot(
                            line,
                            text_w_dip,
                            ctx.dpi,
                            (ctx.viewport_dip.1 * 0.095).clamp(36.0, 96.0),
                            400,
                            frame.sync_quality,
                            doc.timing_provenance,
                            frame.active_lines.iter().find(|a| a.line_index == pi),
                            &mut ctx.services,
                        )
                    {
                        let scale = ctx.dpi / 96.0;
                        let pad_dip = 6.0f32;
                        let gw_px = ((layout.overall_bounds.width + pad_dip * 2.0) * scale)
                            .ceil()
                            .clamp(16.0, 1400.0) as u32;
                        let gh_px = ((layout.overall_bounds.height + pad_dip * 2.0) * scale)
                            .ceil()
                            .clamp(16.0, 320.0) as u32;
                        let glow_key = WordGlowKey {
                            track_generation: eval.track_generation,
                            line_index: pi as u32,
                            token_index: token_key,
                            font_size_q: layout.overall_bounds.height.round() as u32 * 4,
                            glow_radius_q: 16,
                            color_rgba: 0xF2FAA633,
                            dpi_q: (ctx.dpi * 4.0) as u32,
                            width_px: gw_px,
                            height_px: gh_px,
                        };
                        let glow = ctx
                            .services
                            .word_glow
                            .get_or_bake_text_glow(
                                ctx.d2d_dc,
                                glow_key,
                                &layout,
                                D2D1_COLOR_F {
                                    r: 0.98,
                                    g: 0.65,
                                    b: 0.20,
                                    a: 0.95,
                                },
                                4.5,
                                pad_dip,
                                ctx.dpi,
                            )
                            .map(|(bmp, did_bake)| {
                                if did_bake {
                                    rebound_target = true;
                                }
                                bmp
                            });

                        let h = layout.overall_bounds.height.max(28.0);
                        self.slots.push(PreparedSlotVisual {
                            layout,
                            highlight: hl,
                            glow,
                            is_primary: true,
                            is_background: false,
                            is_rtl,
                            opacity: self.active_fade,
                            y_dip: cursor_y,
                        });
                        cursor_y += h + 6.0;
                    }

                    // Overlapping secondary / duet vocal line (preserving dual vocals cleanly).
                    if let Some(sec) = frame
                        .active_lines
                        .iter()
                        .find(|a| Some(a.line_index) != frame.primary_line_index)
                        && let Some(line) = doc.lines.get(sec.line_index)
                        && let Some((layout, hl, is_rtl, _)) = self.build_line_slot(
                            line,
                            text_w_dip,
                            ctx.dpi,
                            16.5,
                            600,
                            frame.sync_quality,
                            doc.timing_provenance,
                            Some(sec),
                            &mut ctx.services,
                        )
                    {
                        let h = layout.overall_bounds.height.max(22.0);
                        self.slots.push(PreparedSlotVisual {
                            layout,
                            highlight: hl,
                            glow: None,
                            is_primary: false,
                            is_background: true,
                            is_rtl,
                            opacity: 0.85,
                            y_dip: cursor_y,
                        });
                        cursor_y += h + 6.0;
                    }
                }
            } else {
                let (view, _k) = build_overlay_view(
                    eval.track_generation,
                    LyricsRenderStyle::Classic,
                    eval.source_state,
                    eval.doc.as_ref(),
                    eval.frame.as_ref(),
                );
                if let Some(OverlayContent {
                    primary: Some(OverlayViewLine { text, is_rtl, .. }),
                    ..
                }) = view
                {
                    let dummy = LyricLine {
                        start_ms: 0,
                        end_ms: None,
                        text,
                        transliteration: None,
                        translation: None,
                        agent: VocalAgent::Main,
                        is_background: false,
                        tokens: Vec::new(),
                        tokens_provenance: TimingProvenance::Untimed,
                    };
                    if let Some((layout, hl, _, _)) = self.build_line_slot(
                        &dummy,
                        text_w_dip,
                        ctx.dpi,
                        18.0,
                        600,
                        SyncQuality::Unsynchronized,
                        TimingProvenance::Untimed,
                        None,
                        &mut ctx.services,
                    ) {
                        let h = layout.overall_bounds.height.max(24.0);
                        self.slots.push(PreparedSlotVisual {
                            layout,
                            highlight: hl,
                            glow: None,
                            is_primary: true,
                            is_background: false,
                            is_rtl,
                            opacity: 1.0,
                            y_dip: cursor_y,
                        });
                        cursor_y += h + 6.0;
                    }
                }
            }

            // Explicit provenance notice only when non-genuine word timing is shown.
            if matches!(
                eval.source_state,
                OverlaySourceState::Ready | OverlaySourceState::Instrumental
            ) && let Some(doc) = eval.doc.as_ref()
                && matches!(
                    doc.timing_provenance,
                    TimingProvenance::InferredFromLine | TimingProvenance::Interpolated
                )
            {
                let hkey = TypographyLayoutKey::new(
                    "Inferred timing".to_string(),
                    TypographyFormatSpec::new(
                        FontFamilyKind::SansSerif,
                        None,
                        10.5,
                        500,
                        true,
                        false,
                    ),
                    text_w_dip,
                    24.0,
                    ctx.dpi,
                    false,
                    &[],
                );
                self.header_layout = ctx.services.typography.get_or_build_layout(hkey);
            }

            let top = (ctx.viewport_dip.1 - (cursor_y - 6.0)) * 0.5 - 2.0;
            for slot in &mut self.slots {
                slot.y_dip += top;
            }
            rebound_target
        }

        fn render(&mut self, frame: &mut RenderFrameContext<'_>, eval: &SyncEvalResult) {
            // SAFETY: Valid COM render target and device context inside active BeginDraw.
            unsafe {
                frame.d2d_rt.Clear(Some(&self.clear_color()));
                if let Some(hdr) = &self.header_layout
                    && let Ok(hb) = frame.d2d_dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 0.64,
                            g: 0.78,
                            b: 0.96,
                            a: 0.72,
                        },
                        None,
                    )
                    && let Ok(h_base) = hb.cast::<ID2D1Brush>()
                {
                    hdr.draw_isolated(frame.d2d_rt, (self.h_pad_dip, 3.0), &h_base, &[]);
                }

                for slot in &self.slots {
                    let y = slot.y_dip + 6.0 * (1.0 - self.active_fade);
                    if slot.is_primary
                        && let Some(star) = frame
                            .services
                            .atlas
                            .sprite(crate::gpu_resources::SpriteKind::RadialStarFlare)
                    {
                        let time = (eval.effective_position_ms % 60000) as f32 * 0.001;
                        for i in 0..14 {
                            let phase = i as f32 * 2.4;
                            let pulse = (time * 3.0 + phase).sin() * 0.5 + 0.5;
                            let x = frame.viewport_dip.0 * 0.5
                                + phase.cos() * (slot.layout.overall_bounds.width * 0.5 + 52.0);
                            let cy = frame.viewport_dip.1 * 0.5 + phase.sin() * 70.0;
                            let r = 3.0 + 9.0 * pulse;
                            frame.d2d_rt.DrawBitmap(
                                star,
                                Some(&D2D_RECT_F {
                                    left: x - r,
                                    top: cy - r,
                                    right: x + r,
                                    bottom: cy + r,
                                }),
                                pulse * slot.opacity,
                                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                None,
                            );
                        }
                    }
                    if let Some(glow_bmp) = &slot.glow {
                        let px_sz = glow_bmp.GetPixelSize();
                        let scale = frame.dpi / 96.0;
                        let gw_dip = px_sz.width as f32 / scale;
                        let gh_dip = px_sz.height as f32 / scale;
                        frame.d2d_rt.DrawBitmap(
                            glow_bmp,
                            Some(&D2D_RECT_F {
                                left: self.h_pad_dip + slot.layout.overall_bounds.left - 6.0,
                                top: y - 6.0,
                                right: self.h_pad_dip + slot.layout.overall_bounds.left - 6.0
                                    + gw_dip,
                                bottom: y - 6.0 + gh_dip,
                            }),
                            slot.opacity,
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }

                    let base_color = if slot.is_primary {
                        D2D1_COLOR_F {
                            r: 0.91,
                            g: 0.65,
                            b: 0.26,
                            a: slot.opacity,
                        }
                    } else if slot.is_background {
                        D2D1_COLOR_F {
                            r: 0.62,
                            g: 0.76,
                            b: 0.96,
                            a: slot.opacity,
                        }
                    } else {
                        D2D1_COLOR_F {
                            r: 0.70,
                            g: 0.74,
                            b: 0.82,
                            a: slot.opacity,
                        }
                    };
                    let sung_color = D2D1_COLOR_F {
                        r: 1.0,
                        g: 0.87,
                        b: 0.63,
                        a: slot.opacity,
                    };
                    draw_progressive_cached_layout(
                        frame.d2d_rt,
                        frame.d2d_dc,
                        &slot.layout,
                        (self.h_pad_dip, y),
                        &slot.highlight,
                        base_color,
                        sung_color,
                        slot.is_rtl,
                    );
                }
            }
        }

        fn invalidate_dpi(&mut self, _new_dpi: f32, _viewport_dip: (f32, f32)) {
            self.slots.clear();
            self.header_layout = None;
        }

        fn release_gpu_resources(&mut self) {
            self.slots.clear();
            self.header_layout = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LyricToken;

    #[test]
    fn clip_rects_handle_wrapped_multi_rect_and_rtl_without_bounds_errors() {
        let wrapped = vec![
            RectF {
                left: 10.0,
                top: 0.0,
                width: 60.0,
                height: 20.0,
            },
            RectF {
                left: 0.0,
                top: 22.0,
                width: 40.0,
                height: 20.0,
            },
        ];

        assert!(compute_clip_rects_for_progress(&wrapped, 0.0, false).is_empty());
        assert!(compute_clip_rects_for_progress(&wrapped, f32::NAN, false).is_empty());

        // 50% of total width (100 DIP) -> first line 50 DIP out of 60 DIP (LTR).
        let mid_ltr = compute_clip_rects_for_progress(&wrapped, 0.50, false);
        assert_eq!(mid_ltr.len(), 1);
        assert!((mid_ltr[0].left - 10.0).abs() < 1e-4);
        assert!((mid_ltr[0].width - 50.0).abs() < 1e-4);

        // 80% of 100 DIP -> full line 1 (60) + 20 DIP on wrapped line 2.
        let wrap_ltr = compute_clip_rects_for_progress(&wrapped, 0.80, false);
        assert_eq!(wrap_ltr.len(), 2);
        assert!((wrap_ltr[0].width - 60.0).abs() < 1e-4);
        assert!((wrap_ltr[1].left - 0.0).abs() < 1e-4);
        assert!((wrap_ltr[1].width - 20.0).abs() < 1e-4);

        // RTL partial box fills right-to-left inside the rect cleanly.
        let rtl_box = [RectF {
            left: 100.0,
            top: 0.0,
            width: 80.0,
            height: 22.0,
        }];
        let rtl_quarter = compute_clip_rects_for_progress(&rtl_box, 0.25, true);
        assert_eq!(rtl_quarter.len(), 1);
        assert!((rtl_quarter[0].left - 160.0).abs() < 1e-4);
        assert!((rtl_quarter[0].width - 20.0).abs() < 1e-4);
    }

    #[test]
    fn highlight_plan_distinguishes_line_only_from_genuine_and_inferred_words() {
        let line_only = LyricLine {
            start_ms: 1000,
            end_ms: Some(4000),
            text: "No fake word timings".to_string(),
            transliteration: None,
            translation: None,
            agent: VocalAgent::Main,
            is_background: false,
            tokens: Vec::new(),
            tokens_provenance: TimingProvenance::GenuineProvider,
        };
        let active_st = ActiveLineState {
            line_index: 0,
            line_progress: 0.4,
            active_token: None,
            agent: VocalAgent::Main,
            is_background: false,
        };
        let plan_line = compute_line_highlight_plan(
            &line_only,
            SyncQuality::Line,
            TimingProvenance::GenuineProvider,
            Some(&active_st),
        );
        assert!(!plan_line.uses_word_tokens);
        assert!(plan_line.full_line_lit);
        assert!(plan_line.token_progresses.is_empty());

        let word_line = LyricLine {
            start_ms: 1000,
            end_ms: Some(3000),
            text: "Hello world".to_string(),
            transliteration: None,
            translation: None,
            agent: VocalAgent::Main,
            is_background: false,
            tokens: vec![
                LyricToken {
                    start_ms: 1000,
                    end_ms: Some(2000),
                    text: "Hello".to_string(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 2000,
                    end_ms: Some(3000),
                    text: "world".to_string(),
                    is_background: false,
                    is_syllable: false,
                },
            ],
            tokens_provenance: TimingProvenance::InferredFromLine,
        };
        let active_w = ActiveLineState {
            line_index: 0,
            line_progress: 0.75,
            active_token: Some(crate::sync::ActiveTokenState {
                token_index: 1,
                progress: 0.5,
                is_background: false,
                is_syllable: false,
            }),
            agent: VocalAgent::Main,
            is_background: false,
        };
        let plan_inferred = compute_line_highlight_plan(
            &word_line,
            SyncQuality::Word,
            TimingProvenance::InferredFromLine,
            Some(&active_w),
        );
        assert_eq!(
            classic_word(&word_line, SyncQuality::Word, Some(&active_w)),
            None
        );
        let genuine = LyricLine {
            tokens_provenance: TimingProvenance::GenuineProvider,
            ..word_line
        };
        assert_eq!(
            classic_word(&genuine, SyncQuality::Word, Some(&active_w)),
            Some(1)
        );
        assert_eq!(
            classic_word(&genuine, SyncQuality::Syllable, Some(&active_w)),
            None
        );
        assert!(plan_inferred.uses_word_tokens);
        assert!(plan_inferred.timing_inferred);
        assert_eq!(plan_inferred.token_progresses, vec![1.0, 0.5]);
    }

    #[test]
    fn whole_word_units_aggregate_syllables_punctuation_and_unicode() {
        let line = LyricLine {
            start_ms: 1000,
            end_ms: Some(4000),
            text: "(Be-yond) the ho-ri-zon! 👨‍👩‍👧‍👦".to_string(),
            transliteration: None,
            translation: None,
            agent: VocalAgent::Main,
            is_background: false,
            tokens: vec![
                LyricToken {
                    start_ms: 1000,
                    end_ms: Some(1300),
                    text: "Be-".into(),
                    is_background: false,
                    is_syllable: true,
                },
                LyricToken {
                    start_ms: 1300,
                    end_ms: Some(1700),
                    text: "yond".into(),
                    is_background: false,
                    is_syllable: true,
                },
                LyricToken {
                    start_ms: 1800,
                    end_ms: Some(2200),
                    text: "the".into(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 2300,
                    end_ms: Some(2600),
                    text: "ho-".into(),
                    is_background: false,
                    is_syllable: true,
                },
                LyricToken {
                    start_ms: 2600,
                    end_ms: Some(2900),
                    text: "ri-".into(),
                    is_background: false,
                    is_syllable: true,
                },
                LyricToken {
                    start_ms: 2900,
                    end_ms: Some(3400),
                    text: "zon".into(),
                    is_background: false,
                    is_syllable: true,
                },
                LyricToken {
                    start_ms: 3500,
                    end_ms: Some(4000),
                    text: "👨‍👩‍👧‍👦".into(),
                    is_background: false,
                    is_syllable: false,
                },
            ],
            tokens_provenance: TimingProvenance::GenuineProvider,
        };
        let units = build_word_reveal_units(&line);
        assert_eq!(units.len(), 4);
        assert_eq!(
            &line.text[units[0].byte_start..units[0].byte_end],
            "(Be-yond)"
        );
        assert_eq!(units[0].start_ms, 1000);
        assert_eq!(&line.text[units[1].byte_start..units[1].byte_end], "the");
        assert_eq!(units[1].start_ms, 1800);
        assert_eq!(
            &line.text[units[2].byte_start..units[2].byte_end],
            "ho-ri-zon!"
        );
        assert_eq!(units[2].start_ms, 2300);
        assert_eq!(&line.text[units[3].byte_start..units[3].byte_end], "👨‍👩‍👧‍👦");
        assert_eq!(units[3].start_ms, 3500);

        // No intermediate timestamp can activate only part of a word.
        assert_eq!(
            active_word_reveal_mask(&units, 999),
            vec![false, false, false, false]
        );
        assert_eq!(
            active_word_reveal_mask(&units, 1000),
            vec![true, false, false, false]
        );
        assert_eq!(
            active_word_reveal_mask(&units, 1850),
            vec![true, true, false, false]
        );
        assert_eq!(
            active_word_reveal_mask(&units, 2350),
            vec![true, true, true, false]
        );
        assert_eq!(
            active_word_reveal_mask(&units, 3500),
            vec![true, true, true, true]
        );

        // Unicode combining marks, RTL Arabic ligature words, and line-only provenance preservation
        let rtl_comb = LyricLine {
            start_ms: 0,
            end_ms: Some(3000),
            text: "Café شمس الليل".to_string(),
            transliteration: None,
            translation: None,
            agent: VocalAgent::Main,
            is_background: false,
            tokens: vec![
                LyricToken {
                    start_ms: 0,
                    end_ms: Some(800),
                    text: "Café".into(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 800,
                    end_ms: Some(1500),
                    text: "شمس".into(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 1500,
                    end_ms: Some(2500),
                    text: "الليل".into(),
                    is_background: false,
                    is_syllable: false,
                },
            ],
            tokens_provenance: TimingProvenance::GenuineProvider,
        };
        let rtl_units = build_word_reveal_units(&rtl_comb);
        assert_eq!(rtl_units.len(), 3);
        assert_eq!(
            &rtl_comb.text[rtl_units[0].byte_start..rtl_units[0].byte_end],
            "Café"
        );
        assert_eq!(
            &rtl_comb.text[rtl_units[1].byte_start..rtl_units[1].byte_end],
            "شمس"
        );
        assert_eq!(
            &rtl_comb.text[rtl_units[2].byte_start..rtl_units[2].byte_end],
            "الليل"
        );

        // Trailing-space word tokens from providers like LyricsPlus/TTML must remain separate words.
        let spaced = LyricLine {
            start_ms: 1000,
            end_ms: Some(3200),
            text: "Beyond the horizon".to_string(),
            transliteration: None,
            translation: None,
            agent: VocalAgent::Main,
            is_background: false,
            tokens: vec![
                LyricToken {
                    start_ms: 1000,
                    end_ms: Some(1500),
                    text: "Beyond ".into(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 1500,
                    end_ms: Some(1900),
                    text: "the ".into(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 1900,
                    end_ms: Some(2400),
                    text: "ho".into(),
                    is_background: false,
                    is_syllable: true,
                },
                LyricToken {
                    start_ms: 2400,
                    end_ms: Some(3200),
                    text: "rizon".into(),
                    is_background: false,
                    is_syllable: true,
                },
            ],
            tokens_provenance: TimingProvenance::GenuineProvider,
        };
        let spaced_units = build_word_reveal_units(&spaced);
        assert_eq!(spaced_units.len(), 3);
        assert_eq!(
            &spaced.text[spaced_units[0].byte_start..spaced_units[0].byte_end],
            "Beyond"
        );
        assert_eq!(
            &spaced.text[spaced_units[1].byte_start..spaced_units[1].byte_end],
            "the"
        );
        assert_eq!(
            &spaced.text[spaced_units[2].byte_start..spaced_units[2].byte_end],
            "horizon"
        );
        assert_eq!(
            active_word_reveal_mask(&spaced_units, 1200),
            vec![true, false, false]
        );
        assert_eq!(
            active_word_reveal_mask(&spaced_units, 1600),
            vec![true, true, false]
        );
        assert_eq!(
            active_word_reveal_mask(&spaced_units, 2000),
            vec![true, true, true]
        );
    }

    #[test]
    fn music_moves_us_forward_word_sync_and_seek_pause_repeat_semantics() {
        let line = LyricLine {
            start_ms: 100,
            end_ms: Some(1600),
            text: "Music moves us forward moves".to_string(),
            transliteration: None,
            translation: None,
            agent: VocalAgent::Main,
            is_background: false,
            tokens: vec![
                LyricToken {
                    start_ms: 100,
                    end_ms: Some(400),
                    text: "Music ".into(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 400,
                    end_ms: Some(800),
                    text: "moves ".into(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 800,
                    end_ms: Some(1200),
                    text: "us ".into(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 1200,
                    end_ms: Some(1500),
                    text: "forward ".into(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 1500,
                    end_ms: Some(1600),
                    text: "moves".into(),
                    is_background: false,
                    is_syllable: false,
                },
            ],
            tokens_provenance: TimingProvenance::GenuineProvider,
        };
        let units = build_word_reveal_units(&line);
        assert_eq!(units.len(), 5);
        // Before first timestamp: no words visible.
        assert_eq!(active_word_reveal_mask(&units, 99), vec![false; 5]);
        // Progressive timestamps reveal complete words individually; repeated "moves" stays independent.
        assert_eq!(
            active_word_reveal_mask(&units, 100),
            vec![true, false, false, false, false]
        );
        assert_eq!(
            active_word_reveal_mask(&units, 400),
            vec![true, true, false, false, false]
        );
        assert_eq!(
            active_word_reveal_mask(&units, 800),
            vec![true, true, true, false, false]
        );
        assert_eq!(
            active_word_reveal_mask(&units, 1200),
            vec![true, true, true, true, false]
        );
        assert_eq!(active_word_reveal_mask(&units, 1500), vec![true; 5]);
        // Seeking backward cleanly hides future words again.
        assert_eq!(
            active_word_reveal_mask(&units, 550),
            vec![true, true, false, false, false]
        );
    }
}
