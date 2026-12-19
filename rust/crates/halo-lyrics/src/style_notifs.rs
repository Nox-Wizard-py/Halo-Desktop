//! Substage 3C: Native Notifs lock-screen-inspired fullscreen lyrics renderer.
//!
//! Renders local clock/date (cached per minute), current track pill, and up to 6 layered
//! glass notification lyric cards, isolating settled card bitmaps in `SettledCardCache` from
//! the live word-highlighted top notification card.

use std::collections::VecDeque;

use crate::animation::{SpringState, clamp_dt};
use crate::coordinator::{SyncEvalResult, TrackHeaderInfo};
use crate::model::LyricsDocument;
use crate::overlay::LyricsRenderStyle;

pub const NOTIFS_MAX_VISIBLE: usize = 6;
pub const NOTIFS_SPRING_ZETA: f32 = 0.80;
pub const NOTIFS_SPRING_OMEGA: f32 = 24.0;
pub const NOTIFS_ENTRY_DISPLACEMENT_DIP: f32 = 32.0;
pub const NOTIFS_DEPTH_SCALE_STEP: f32 = 0.022;
pub const NOTIFS_DEPTH_OPACITY_STEP: f32 = 0.16;

/// Responsive notification column width constrained safely for narrow displays & DPI.
#[inline]
pub fn notifs_column_width_dip(viewport_w_dip: f32) -> f32 {
    if !viewport_w_dip.is_finite() || viewport_w_dip <= 0.0 {
        return 340.0;
    }
    let avail = (viewport_w_dip - 32.0).max(240.0);
    (viewport_w_dip * 0.33).clamp(340.0, 520.0).min(avail)
}

#[inline]
pub fn notifs_depth_scale(depth: usize) -> f32 {
    (1.0 - NOTIFS_DEPTH_SCALE_STEP * depth as f32).max(0.86)
}

#[inline]
pub fn notifs_depth_opacity(depth: usize) -> f32 {
    (1.0 - NOTIFS_DEPTH_OPACITY_STEP * depth as f32).max(0.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LocalClockStamp {
    pub year: u16,
    pub month: u16,
    pub day_of_week: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
}

impl LocalClockStamp {
    pub fn format_time_and_date(self) -> (String, String) {
        let time_str = format!("{:02}:{:02}", self.hour % 24, self.minute % 60);
        let weekday = match self.day_of_week {
            0 => "Sunday",
            1 => "Monday",
            2 => "Tuesday",
            3 => "Wednesday",
            4 => "Thursday",
            5 => "Friday",
            6 => "Saturday",
            _ => "Day",
        };
        let month_name = match self.month {
            1 => "January",
            2 => "February",
            3 => "March",
            4 => "April",
            5 => "May",
            6 => "June",
            7 => "July",
            8 => "August",
            9 => "September",
            10 => "October",
            11 => "November",
            12 => "December",
            _ => "Month",
        };
        let date_str = format!("{weekday}, {month_name} {}", self.day.clamp(1, 31));
        (time_str, date_str)
    }
}

#[cfg(windows)]
pub mod gpu {
    use super::*;
    use crate::gpu_resources::gpu_services::{linear, rgba};
    use crate::gpu_resources::{GlassMaterialSpec, SettledCardKey, SpriteKind};
    use crate::model::{LyricLine, SyncQuality, TimingProvenance, VocalAgent};
    use crate::style_renderer::gpu::{
        PrepareContext, RenderFrameContext, StyleRenderer, draw_whole_word_cached_layout,
    };
    use crate::style_renderer::{
        LineHighlightPlan, WordRevealUnit, build_word_reveal_units, compute_line_highlight_plan,
    };
    use crate::typography::dwrite_engine::CachedTextLayout;
    use crate::typography::{
        FontFamilyKind, RectF, TypographyFormatSpec, TypographyLayoutKey, align_tokens_to_graphemes,
    };
    use std::hash::{Hash, Hasher};
    use std::sync::Arc;
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D_RECT_F, D2D1_COLOR_F, D2D1_GRADIENT_STOP,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_EXTEND_MODE_CLAMP,
        D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES, D2D1_ROUNDED_RECT, ID2D1Bitmap1, ID2D1Brush,
        ID2D1RenderTarget,
    };
    use windows::core::Interface;

    #[repr(C)]
    #[derive(Default)]
    struct WinSystemTime {
        w_year: u16,
        w_month: u16,
        w_day_of_week: u16,
        w_day: u16,
        w_hour: u16,
        w_minute: u16,
        w_second: u16,
        w_milliseconds: u16,
    }

    unsafe extern "system" {
        fn GetLocalTime(lp_system_time: *mut WinSystemTime);
    }

    fn current_local_clock() -> LocalClockStamp {
        let mut st = WinSystemTime::default();
        // SAFETY: Valid writable stack `WinSystemTime` matching Win32 `SYSTEMTIME` ABI.
        unsafe {
            GetLocalTime(&mut st);
        }
        LocalClockStamp {
            year: st.w_year,
            month: st.w_month,
            day_of_week: st.w_day_of_week,
            day: st.w_day,
            hour: st.w_hour,
            minute: st.w_minute,
        }
    }

    fn notification_shell(
        rt: &ID2D1RenderTarget,
        rect: D2D_RECT_F,
        kind: SpriteKind,
        icon: Option<&ID2D1Bitmap1>,
        active: bool,
    ) {
        let tint = match kind {
            SpriteKind::AppMessages => 0x35d467,
            SpriteKind::AppMusic => 0xff365d,
            SpriteKind::AppNotes => 0xf9c629,
            SpriteKind::AppMaps => 0x449dff,
            _ => 0x2dc2ff,
        };
        let r = D2D1_ROUNDED_RECT {
            rect,
            radiusX: 18.0,
            radiusY: 18.0,
        };
        let x = rect.left;
        let y = rect.top;
        let mid = (x + rect.right) * 0.5;
        // SAFETY: The same card is drawn in the live pass and into the history cache.
        unsafe {
            if let Ok(bg) = linear(
                rt,
                (x, y),
                (x, y + 38.0),
                [
                    (0.0, 0x494c56, 0.95),
                    (0.42, 0x1c2129, 0.92),
                    (1.0, 0x131822, 0.84),
                ],
            ) {
                rt.FillRoundedRectangle(&r, &bg);
            }
            if let Ok(app) = linear(
                rt,
                (x, y),
                (mid, rect.bottom),
                [(0.0, tint, 0.22), (1.0, tint, 0.0)],
            ) {
                rt.FillRoundedRectangle(&r, &app);
            }
            let alpha = if active { 0.95 } else { 0.54 };
            if let Ok(rim) = linear(
                rt,
                (x, y),
                (rect.right, y),
                [
                    (0.0, 0xe5f6ff, alpha * 0.85),
                    (0.55, 0xbacdec, alpha * 0.18),
                    (1.0, 0x8394bc, alpha * 0.54),
                ],
            ) {
                rt.DrawRoundedRectangle(&r, &rim, if active { 1.2 } else { 0.9 }, None);
            }
            let top = (y + rect.bottom) * 0.5 - 15.5;
            if let Some(icon) = icon {
                rt.DrawBitmap(
                    icon,
                    Some(&D2D_RECT_F {
                        left: x + 13.0,
                        top,
                        right: x + 44.0,
                        bottom: top + 31.0,
                    }),
                    1.0,
                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                    None,
                );
            }
        }
    }

    fn notification_app(idx: usize) -> (&'static str, SpriteKind) {
        match idx % 5 {
            0 => ("Messages", SpriteKind::AppMessages),
            1 => ("Music", SpriteKind::AppMusic),
            2 => ("Notes", SpriteKind::AppNotes),
            3 => ("Maps", SpriteKind::AppMaps),
            _ => ("Mail", SpriteKind::AppMail),
        }
    }

    struct ActiveNotifCard {
        age: Option<Arc<CachedTextLayout>>,
        label: Option<Arc<CachedTextLayout>>,
        icon: SpriteKind,
        width_dip: f32,
        height_dip: f32,
        layout: Arc<CachedTextLayout>,
        highlight: LineHighlightPlan,
        word_units: Vec<WordRevealUnit>,
    }

    struct SettledNotifCard {
        age: Option<Arc<CachedTextLayout>>,
        depth: usize,
        width_dip: f32,
        height_dip: f32,
        bitmap: ID2D1Bitmap1,
    }

    /// Lock-screen notification cascade renderer cleanly separating active highlight from `SettledCardCache`.
    pub struct NativeNotifsRenderer {
        track_gen: u64,
        doc_rev: u64,
        history: VecDeque<usize>,
        last_primary_idx: Option<usize>,
        entry_spring: SpringState,
        clock_stamp: LocalClockStamp,
        clock_layout: Option<Arc<CachedTextLayout>>,
        date_layout: Option<Arc<CachedTextLayout>>,
        track_title_layout: Option<Arc<CachedTextLayout>>,
        active_card: Option<ActiveNotifCard>,
        settled_cards: Vec<SettledNotifCard>,
        col_w_dip: f32,
    }

    impl Default for NativeNotifsRenderer {
        fn default() -> Self {
            Self {
                track_gen: 0,
                doc_rev: 0,
                history: VecDeque::with_capacity(NOTIFS_MAX_VISIBLE),
                last_primary_idx: None,
                entry_spring: SpringState::new(0.0),
                clock_stamp: LocalClockStamp::default(),
                clock_layout: None,
                date_layout: None,
                track_title_layout: None,
                active_card: None,
                settled_cards: Vec::with_capacity(NOTIFS_MAX_VISIBLE),
                col_w_dip: 420.0,
            }
        }
    }

    impl NativeNotifsRenderer {
        fn push_history_line(&mut self, line_idx: usize) {
            if self.history.front() == Some(&line_idx) {
                return;
            }
            self.history.retain(|&x| x != line_idx);
            self.history.push_front(line_idx);
            while self.history.len() > NOTIFS_MAX_VISIBLE {
                self.history.pop_back();
            }
            self.entry_spring.value = -NOTIFS_ENTRY_DISPLACEMENT_DIP;
            self.entry_spring.velocity = 0.0;
        }

        fn ensure_clock_layouts(
            &mut self,
            services: &mut crate::style_renderer::gpu::RenderServices<'_>,
            dpi: f32,
        ) {
            let now = current_local_clock();
            if now != self.clock_stamp || self.clock_layout.is_none() {
                self.clock_stamp = now;
                let (t_str, d_str) = now.format_time_and_date();
                let t_fmt = TypographyFormatSpec::new(
                    FontFamilyKind::SansSerif,
                    Some("Segoe UI"),
                    61.0,
                    700,
                    true,
                    false,
                );
                let d_fmt = TypographyFormatSpec::new(
                    FontFamilyKind::SansSerif,
                    Some("Segoe UI"),
                    13.0,
                    500,
                    true,
                    false,
                );
                self.clock_layout =
                    services
                        .typography
                        .get_or_build_layout(TypographyLayoutKey::new(
                            t_str,
                            t_fmt,
                            self.col_w_dip,
                            84.0,
                            dpi,
                            false,
                            &[],
                        ));
                self.date_layout =
                    services
                        .typography
                        .get_or_build_layout(TypographyLayoutKey::new(
                            d_str,
                            d_fmt,
                            self.col_w_dip,
                            32.0,
                            dpi,
                            false,
                            &[],
                        ));
            }
        }
    }

    impl StyleRenderer for NativeNotifsRenderer {
        fn style_id(&self) -> LyricsRenderStyle {
            LyricsRenderStyle::NativeNotifs
        }

        fn requires_opaque_fullscreen(&self) -> bool {
            true
        }

        fn is_fullscreen_layout(&self) -> bool {
            true
        }

        fn clear_color(&self) -> D2D1_COLOR_F {
            D2D1_COLOR_F {
                r: 0.03,
                g: 0.04,
                b: 0.07,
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
            self.history.clear();
            self.last_primary_idx = None;
            self.entry_spring.snap(0.0);
            self.active_card = None;
            self.settled_cards.clear();
            self.track_title_layout = None;
        }

        fn on_seek_or_offset(&mut self, eval: &SyncEvalResult) {
            self.history.clear();
            if let Some(pi) = eval.frame.as_ref().and_then(|f| f.primary_line_index) {
                self.history.push_front(pi);
                for prev in (pi.saturating_sub(NOTIFS_MAX_VISIBLE - 1)..pi).rev() {
                    if self.history.len() < NOTIFS_MAX_VISIBLE {
                        self.history.push_back(prev);
                    }
                }
                self.last_primary_idx = Some(pi);
            } else {
                self.last_primary_idx = None;
            }
            self.entry_spring.snap(0.0);
        }

        fn tick(&mut self, dt_sec: f32, eval: &SyncEvalResult) -> bool {
            let dt = clamp_dt(dt_sec);
            let cur_primary = eval.frame.as_ref().and_then(|f| f.primary_line_index);
            if cur_primary != self.last_primary_idx {
                self.last_primary_idx = cur_primary;
                if let Some(pi) = cur_primary {
                    if self.history.is_empty() {
                        self.on_seek_or_offset(eval);
                    } else {
                        self.push_history_line(pi);
                    }
                }
            }

            if !self.entry_spring.is_settled(0.0, 0.15, 0.5) {
                self.entry_spring
                    .step(0.0, NOTIFS_SPRING_OMEGA, NOTIFS_SPRING_ZETA, dt);
            }

            let spring_moving = !self.entry_spring.is_settled(0.0, 0.15, 0.5);
            let word_active = eval.is_advancing
                && eval.frame.as_ref().is_some_and(|f| {
                    matches!(f.sync_quality, SyncQuality::Word | SyncQuality::Syllable)
                        && !f.in_instrumental
                });
            spring_moving || word_active
        }

        fn prepare_gpu(&mut self, ctx: &mut PrepareContext<'_>, eval: &SyncEvalResult) -> bool {
            let mut rebound = false;
            self.active_card = None;
            self.settled_cards.clear();

            let vw = ctx.viewport_dip.0.max(360.0);
            self.col_w_dip = notifs_column_width_dip(vw);
            let scale = ctx.dpi / 96.0;

            let _ = ctx.services.atlas.ensure_ready(
                ctx.d3d_device,
                ctx.d3d_context,
                ctx.d2d_dc,
                ctx.services.device_generation,
                ctx.dpi,
            );
            ctx.services.artwork.ensure_gpu_bitmaps(
                ctx.d2d_dc,
                ctx.services.device_generation,
                ctx.dpi,
            );
            self.ensure_clock_layouts(&mut ctx.services, ctx.dpi);

            // Track info pill layouts (pure metadata without hardcoding fake providers).
            let title_str = eval
                .track_meta
                .as_ref()
                .map(|m| m.title.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Halo Desktop")
                .to_string();
            let artist_str = eval
                .track_meta
                .as_ref()
                .map(|m| m.artist.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Paused")
                .to_string();
            let pill_text_w = (self.col_w_dip - 32.0).min(280.0);
            self.track_title_layout =
                ctx.services
                    .typography
                    .get_or_build_layout(TypographyLayoutKey::new(
                        format!("♪  {title_str}  ·  {artist_str}"),
                        TypographyFormatSpec::new(
                            FontFamilyKind::SansSerif,
                            Some("Segoe UI"),
                            10.5,
                            500,
                            true,
                            false,
                        ),
                        pill_text_w,
                        22.0,
                        ctx.dpi,
                        false,
                        &[],
                    ));
            let Some(doc) = eval.doc.as_ref() else {
                return false;
            };
            let Some(frame) = eval.frame.as_ref() else {
                return false;
            };

            // Seed history on initial frame if needed.
            if self.history.is_empty() && frame.primary_line_index.is_some() {
                self.on_seek_or_offset(eval);
            }

            let card_text_w = (self.col_w_dip - 64.0).max(180.0);

            if doc.instrumental || frame.in_instrumental {
                let instr = LyricLine {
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
                if let Some(layout) =
                    ctx.services
                        .typography
                        .get_or_build_layout(TypographyLayoutKey::new(
                            instr.text.clone(),
                            TypographyFormatSpec::new(
                                FontFamilyKind::SansSerif,
                                Some("Segoe UI"),
                                17.0,
                                600,
                                false,
                                true,
                            ),
                            card_text_w,
                            120.0,
                            ctx.dpi,
                            false,
                            &[],
                        ))
                {
                    let h = (layout.overall_bounds.height + 40.0).clamp(64.0, 140.0);
                    self.active_card = Some(ActiveNotifCard {
                        age: None,
                        label: None,
                        icon: SpriteKind::AppMusic,
                        width_dip: self.col_w_dip,
                        height_dip: h,
                        layout,
                        highlight: compute_line_highlight_plan(
                            &instr,
                            SyncQuality::Line,
                            TimingProvenance::Untimed,
                            None,
                        ),
                        word_units: Vec::new(),
                    });
                }
                return false;
            }

            for (depth, line_idx) in self.history.iter().copied().enumerate() {
                if depth >= NOTIFS_MAX_VISIBLE {
                    break;
                }
                let Some(line) = doc.lines.get(line_idx) else {
                    continue;
                };
                if line.text.trim().is_empty() {
                    continue;
                }

                let is_active = depth == 0;
                let (name, icon) = notification_app(line_idx);
                let w = self.col_w_dip * notifs_depth_scale(depth);
                let card_text_w = w - 68.0;
                let age = ctx
                    .services
                    .typography
                    .get_or_build_layout(TypographyLayoutKey::new(
                        ["now", "1m ago", "2m ago", "3m ago", "4m ago", "5m ago"][depth].to_owned(),
                        TypographyFormatSpec::new(
                            FontFamilyKind::SansSerif,
                            Some("Segoe UI"),
                            10.0,
                            400,
                            false,
                            false,
                        ),
                        60.0,
                        18.0,
                        ctx.dpi,
                        false,
                        &[],
                    ));
                let label = ctx
                    .services
                    .typography
                    .get_or_build_layout(TypographyLayoutKey::new(
                        name.to_owned(),
                        TypographyFormatSpec::new(
                            FontFamilyKind::SansSerif,
                            Some("Segoe UI"),
                            11.0,
                            600,
                            false,
                            false,
                        ),
                        card_text_w,
                        18.0,
                        ctx.dpi,
                        false,
                        &[],
                    ));
                let notif_icon = ctx.services.atlas.sprite(icon).cloned();
                let (text, _idx, aligned) = align_tokens_to_graphemes(line);
                let spans: Vec<(u32, u32)> = aligned
                    .iter()
                    .map(|s| (s.utf16_start, s.utf16_len))
                    .collect();
                let fmt = TypographyFormatSpec::new(
                    FontFamilyKind::SansSerif,
                    Some("Segoe UI"),
                    15.0,
                    400,
                    false,
                    true,
                );
                let lkey = TypographyLayoutKey::new(
                    text,
                    fmt,
                    card_text_w,
                    140.0,
                    ctx.dpi,
                    line.is_rtl(),
                    &spans,
                );
                let Some(layout) = ctx.services.typography.get_or_build_layout(lkey) else {
                    continue;
                };
                let card_h = (layout.overall_bounds.height + 38.0).max(59.0);

                if is_active {
                    let act = frame.active_lines.iter().find(|a| a.line_index == line_idx);
                    let hl = compute_line_highlight_plan(
                        line,
                        frame.sync_quality,
                        doc.timing_provenance,
                        act,
                    );
                    let word_units = build_word_reveal_units(line);
                    self.active_card = Some(ActiveNotifCard {
                        width_dip: self.col_w_dip,
                        age,
                        label,
                        icon,
                        height_dip: card_h,
                        layout,
                        highlight: hl,
                        word_units,
                    });
                } else {
                    // Older notification cards are baked cleanly ONCE in SettledCardCache.
                    let w_px = (w * scale).ceil().max(16.0) as u32;
                    let h_px = (card_h * scale).ceil().max(16.0) as u32;
                    let mut vh = std::collections::hash_map::DefaultHasher::new();
                    line.text.hash(&mut vh);
                    let card_key = SettledCardKey {
                        track_generation: eval.track_generation,
                        line_index: line_idx as u32,
                        style_id: LyricsRenderStyle::NativeNotifs as i32,
                        width_px: w_px,
                        height_px: h_px,
                        dpi_q: (ctx.dpi * 4.0) as u32,
                        variant_hash: vh.finish() ^ (self.doc_rev.rotate_left(9)),
                    };

                    if let Some((bmp, did_bake)) = ctx.services.settled_cards.get_or_bake_custom(
                        ctx.d2d_dc,
                        card_key,
                        ctx.dpi,
                        |dc| {
                            let rt: &ID2D1RenderTarget = dc;
                            notification_shell(
                                rt,
                                D2D_RECT_F {
                                    left: 0.5,
                                    top: 0.5,
                                    right: w - 0.5,
                                    bottom: card_h - 0.5,
                                },
                                icon,
                                notif_icon.as_ref(),
                                false,
                            );
                            // SAFETY: Inside the card cache draw pass.
                            unsafe {
                                if let Ok(ink) =
                                    rt.CreateSolidColorBrush(&rgba(0xe3edf9, 1.0), None)
                                {
                                    if let Some(label) = &label {
                                        label.draw_isolated(rt, (55.0, 6.0), &ink, &[]);
                                    }
                                    ink.SetColor(&rgba(0xffffff, 1.0));
                                    layout.draw_isolated(rt, (55.0, 25.0), &ink, &[]);
                                }
                            }
                        },
                    ) {
                        if did_bake {
                            rebound = true;
                        }
                        self.settled_cards.push(SettledNotifCard {
                            age,
                            depth,
                            width_dip: w,
                            height_dip: card_h,
                            bitmap: bmp,
                        });
                    }
                }
            }

            rebound
        }

        fn render(&mut self, frame: &mut RenderFrameContext<'_>, eval: &SyncEvalResult) {
            let vw = frame.viewport_dip.0.max(360.0);
            let vh = frame.viewport_dip.1.max(320.0);
            let col_x = (vw - self.col_w_dip) * 0.5;
            let (hot_rgba, deep_rgba) = frame.services.artwork.palette_colors();

            // SAFETY: Valid D2D target & device context within active BeginDraw.
            unsafe {
                if !crate::coordinator::COVER_ART_BACKDROP_ACTIVE
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    frame.d2d_rt.Clear(Some(&rgba(0, 1.0)));
                }
                for (x, y, base, palette) in [
                    (0.36, 0.27, 0x0b3a48, hot_rgba),
                    (0.64, 0.50, 0x29143a, deep_rgba),
                ] {
                    let mut c = rgba(base, 0.41);
                    c.r += palette[0] * 0.035;
                    c.g += palette[1] * 0.035;
                    c.b += palette[2] * 0.035;
                    let stops = [
                        D2D1_GRADIENT_STOP {
                            position: 0.0,
                            color: c,
                        },
                        D2D1_GRADIENT_STOP {
                            position: 1.0,
                            color: rgba(0, 0.0),
                        },
                    ];
                    if let Ok(sc) = frame.d2d_rt.CreateGradientStopCollection(
                        &stops,
                        windows::Win32::Graphics::Direct2D::D2D1_GAMMA_2_2,
                        D2D1_EXTEND_MODE_CLAMP,
                    ) && let Ok(rb) = frame.d2d_rt.CreateRadialGradientBrush(
                        &D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                            center: windows_numerics::Vector2 {
                                X: vw * x,
                                Y: vh * y,
                            },
                            gradientOriginOffset: Default::default(),
                            radiusX: vw * 0.31,
                            radiusY: vh * 0.49,
                        },
                        None,
                        &sc,
                    ) {
                        frame.d2d_rt.FillRectangle(
                            &D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: vw,
                                bottom: vh,
                            },
                            &rb,
                        );
                    }
                }

                // 1. Lock-screen date + clock header.
                let header_top = (vh * 0.056).max(28.0);
                if let Some(date_l) = &self.date_layout
                    && let Ok(db) = frame.d2d_dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 0.85,
                            g: 0.89,
                            b: 0.96,
                            a: 0.82,
                        },
                        None,
                    )
                    && let Ok(b) = db.cast::<ID2D1Brush>()
                {
                    date_l.draw_isolated(frame.d2d_rt, (col_x, header_top), &b, &[]);
                }
                if let Some(clock_l) = &self.clock_layout
                    && let Ok(cb) = frame.d2d_dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 0.98,
                            g: 0.99,
                            b: 1.0,
                            a: 0.96,
                        },
                        None,
                    )
                    && let Ok(b) = cb.cast::<ID2D1Brush>()
                {
                    clock_l.draw_isolated(frame.d2d_rt, (col_x, header_top + 17.0), &b, &[]);
                }

                // 2. Current track information glass pill.
                let pill_y = header_top + 107.0;
                let pill_h = 26.0f32;
                let pill_w = self.track_title_layout.as_ref().map_or(166.0, |l| {
                    (l.overall_bounds.width + 22.0).clamp(166.0, 300.0)
                });
                let dev_gen = frame.services.device_generation;
                frame.services.glass.paint_shell(
                    frame.d2d_factory,
                    frame.d2d_dc,
                    dev_gen,
                    RectF {
                        left: (vw - pill_w) * 0.5,
                        top: pill_y,
                        width: pill_w,
                        height: pill_h,
                    },
                    &GlassMaterialSpec {
                        corner_radius_dip: 20.0,
                        opacity_scale: 0.95,
                        sheen_progress: None,
                        backdrop_blur_dip: 0.0,
                        top_tint_rgba: [
                            0.08 + hot_rgba[0] * 0.14,
                            0.09 + hot_rgba[1] * 0.14,
                            0.14 + hot_rgba[2] * 0.14,
                            0.74,
                        ],
                        bottom_tint_rgba: [0.04, 0.05, 0.09, 0.86],
                    },
                    None,
                );
                if let Some(title) = &self.track_title_layout
                    && let Ok(ink) = frame.d2d_dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 0.9,
                            g: 0.94,
                            b: 1.0,
                            a: 1.0,
                        },
                        None,
                    )
                    && let Ok(b) = ink.cast::<ID2D1Brush>()
                {
                    frame.d2d_rt.PushAxisAlignedClip(
                        &D2D_RECT_F {
                            left: (vw - pill_w) * 0.5 + 8.0,
                            top: pill_y,
                            right: (vw + pill_w) * 0.5 - 8.0,
                            bottom: pill_y + pill_h,
                        },
                        windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    );
                    title.draw_isolated(
                        frame.d2d_rt,
                        (
                            (vw - title.overall_bounds.width) * 0.5 - title.overall_bounds.left,
                            pill_y + 5.0,
                        ),
                        &b,
                        &[],
                    );
                    frame.d2d_rt.PopAxisAlignedClip();
                }
                let mut cursor_y = pill_y + pill_h + 27.0;
                let max_stack_bottom = vh - 24.0;
                // Age follows stack depth, so it must stay outside the line-keyed bitmap.
                let age_ink = frame
                    .d2d_dc
                    .CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 0.78,
                            g: 0.83,
                            b: 0.93,
                            a: 0.85,
                        },
                        None,
                    )
                    .ok();
                let draw_age =
                    |layout: &Option<Arc<CachedTextLayout>>, top: f32, width: f32, opacity: f32| {
                        if let Some(age) = layout
                            && let Some(ink) = &age_ink
                            && let Ok(b) = ink.cast::<ID2D1Brush>()
                        {
                            b.SetOpacity(opacity);
                            age.draw_isolated(
                                frame.d2d_rt,
                                (
                                    (vw + width) * 0.5 - 13.0 - age.overall_bounds.width,
                                    top + 7.0,
                                ),
                                &b,
                                &[],
                            );
                        }
                    };

                if let Some(active) = &self.active_card {
                    let slide = (active.height_dip + 9.0) * self.entry_spring.value
                        / NOTIFS_ENTRY_DISPLACEMENT_DIP;
                    cursor_y += slide;
                    frame.d2d_rt.PushAxisAlignedClip(
                        &D2D_RECT_F {
                            left: 0.0,
                            top: pill_y + pill_h + 4.0,
                            right: vw,
                            bottom: vh,
                        },
                        windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    );
                    notification_shell(
                        frame.d2d_rt,
                        D2D_RECT_F {
                            left: col_x,
                            top: cursor_y,
                            right: col_x + active.width_dip,
                            bottom: cursor_y + active.height_dip,
                        },
                        active.icon,
                        frame.services.atlas.sprite(active.icon),
                        true,
                    );
                    if let Some(label) = &active.label
                        && let Ok(ink) = frame.d2d_dc.CreateSolidColorBrush(
                            &D2D1_COLOR_F {
                                r: 0.9,
                                g: 0.94,
                                b: 1.0,
                                a: 1.0,
                            },
                            None,
                        )
                        && let Ok(b) = ink.cast::<ID2D1Brush>()
                    {
                        label.draw_isolated(frame.d2d_rt, (col_x + 55.0, cursor_y + 7.0), &b, &[]);
                    }
                    draw_whole_word_cached_layout(
                        frame.d2d_rt,
                        frame.d2d_dc,
                        &active.layout,
                        (col_x + 55.0, cursor_y + 25.0),
                        &active.highlight,
                        &active.word_units,
                        eval.effective_position_ms,
                        D2D1_COLOR_F {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: if active.highlight.uses_word_tokens
                                && !active.highlight.timing_inferred
                            {
                                0.0
                            } else {
                                0.92
                            },
                        },
                        D2D1_COLOR_F {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: 1.0,
                        },
                    );
                    draw_age(&active.age, cursor_y, active.width_dip, 1.0);
                    frame.d2d_rt.PopAxisAlignedClip();
                    cursor_y += active.height_dip + 9.0;
                }

                for scard in &self.settled_cards {
                    if cursor_y >= max_stack_bottom {
                        break;
                    }

                    let d_op = notifs_depth_opacity(scard.depth).max(0.28);
                    let left = (vw - scard.width_dip) * 0.5;
                    frame.d2d_rt.DrawBitmap(
                        &scard.bitmap,
                        Some(&D2D_RECT_F {
                            left,
                            top: cursor_y,
                            right: left + scard.width_dip,
                            bottom: cursor_y + scard.height_dip,
                        }),
                        d_op,
                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                        None,
                    );
                    draw_age(&scard.age, cursor_y, scard.width_dip, d_op);

                    cursor_y += scard.height_dip + 9.0 + 0.5 * scard.depth as f32;
                }
            }
        }

        fn invalidate_dpi(&mut self, _new_dpi: f32, _viewport_dip: (f32, f32)) {
            self.clock_layout = None;
            self.date_layout = None;
            self.track_title_layout = None;
            self.active_card = None;
            self.settled_cards.clear();
        }

        fn release_gpu_resources(&mut self) {
            self.clock_layout = None;
            self.date_layout = None;
            self.track_title_layout = None;
            self.active_card = None;
            self.settled_cards.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifs_column_and_depth_cascade_respect_bounds() {
        assert_eq!(notifs_column_width_dip(1920.0), 520.0);
        assert_eq!(notifs_column_width_dip(1100.0), 363.0);
        assert_eq!(notifs_column_width_dip(320.0), 288.0);

        assert!((notifs_depth_scale(0) - 1.0).abs() < 1e-5);
        assert!((notifs_depth_scale(1) - 0.978).abs() < 1e-5);
        assert!((notifs_depth_scale(4) - 0.912).abs() < 1e-5);
        assert!((notifs_depth_scale(5) - 0.89).abs() < 1e-5);
        assert!((notifs_depth_scale(8) - 0.86).abs() < 1e-5);

        assert!((notifs_depth_opacity(0) - 1.0).abs() < 1e-5);
        assert!((notifs_depth_opacity(1) - 0.84).abs() < 1e-5);
        assert!((notifs_depth_opacity(4) - 0.36).abs() < 1e-5);
        assert_eq!(notifs_depth_opacity(8), 0.0);
    }

    #[test]
    fn clock_stamp_formats_consistently() {
        let stamp = LocalClockStamp {
            year: 2026,
            month: 12,
            day_of_week: 1,
            day: 14,
            hour: 9,
            minute: 5,
        };
        let (t, d) = stamp.format_time_and_date();
        assert_eq!(t, "09:05");
        assert_eq!(d, "Monday, December 14");
    }
}
