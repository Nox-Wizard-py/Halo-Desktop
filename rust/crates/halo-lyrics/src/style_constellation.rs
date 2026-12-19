//! Stage 4.1 (Celestial): Clean-room native Rust `ConstellationRenderer`.
//!
//! Spawns individual lexical words at genuine word-sync onset timestamps anchored to crisp
//! four-point diamond stars above/below each word, connected sequentially by tinted star-to-star
//! polylines with contoured glyph neon glow (`WordGlowCache`), gentle playback-coupled drift
//! (frozen when paused), smooth 1.4 s cluster retirement, optional 20 ambient star particles,
//! and translucent dark desktop scrim (`alpha = 0.88`).

#[cfg(windows)]
pub mod gpu {
    use std::f32::consts::TAU;

    use windows::Win32::Graphics::Direct2D::Common::{
        D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1,
        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, ID2D1Bitmap1, ID2D1Brush, ID2D1DeviceContext,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::core::Interface;
    use windows_numerics::Vector2;

    use crate::animation::{AudioModulation, clamp_dt, smoothstep};
    use crate::coordinator::{SyncEvalResult, TrackHeaderInfo};
    use crate::gpu_resources::WordGlowKey;
    use crate::model::{LyricLine, LyricsDocument, SyncQuality, TimingProvenance};
    use crate::overlay::LyricsRenderStyle;
    use crate::style_renderer::gpu::{PrepareContext, RenderFrameContext, StyleRenderer};
    use crate::style_renderer::{WordRevealUnit, build_word_reveal_units};
    use crate::typography::dwrite_engine::CachedTextLayout;
    use crate::typography::{
        FontFamilyKind, TypographyFormatSpec, TypographyLayoutKey, align_tokens_to_graphemes,
    };

    /// Maximum concurrent constellation word nodes (active + retiring history).
    pub const MAX_CONSTELLATION_NODES: usize = 28;
    /// Ambient flying star particle pool size matching Celestial spec.
    pub const FLYING_STAR_COUNT: usize = 20;
    /// Opaque pure black dark backdrop (`#000000`, alpha `1.0`).
    pub const DEFAULT_BACKDROP_ALPHA: f32 = 1.0;
    /// Retirement fade duration after line change / instrumental transition.
    pub const RETIRE_FADE_SEC: f32 = 1.40;
    /// Gap in DIP between the 4-point star anchor center and the attached word box.
    const STAR_WORD_GAP_DIP: f32 = 10.0;
    /// Dedicated procedural star bitmap resolution in pixels.
    const STAR_BITMAP_PX: u32 = 96;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum StarSide {
        Above,
        Below,
    }

    #[derive(Clone)]
    pub struct ConstellationNode {
        pub id: u64,
        pub line_index: usize,
        pub token_index: usize,
        pub start_ms: u64,
        pub cluster_id: u64,
        pub text: String,
        pub is_rtl: bool,
        pub text_w_dip: f32,
        pub text_h_dip: f32,
        pub anchor_x: f32,
        pub anchor_y: f32,
        pub side: StarSide,
        pub placed: bool,
        pub vx0: f32,
        pub vy0: f32,
        pub float_phase: f32,
        pub born_vis_s: f64,
        pub drift_clock_s: f64,
        pub retired_vis_s: Option<f64>,
        pub is_active: bool,
        pub active_layout: Option<std::sync::Arc<CachedTextLayout>>,
        pub trail_layout: Option<std::sync::Arc<CachedTextLayout>>,
        pub glow_bmp: Option<ID2D1Bitmap1>,
        pub glow_pad_dip: f32,
    }

    #[derive(Debug, Clone, Copy)]
    struct AmbientStarParticle {
        x_norm: f32,
        y_norm: f32,
        vx_norm: f32,
        vy_norm: f32,
        size_dip: f32,
        twinkle_phase: f32,
        twinkle_hz: f32,
    }

    /// Clean-room native Rust renderer for Style ID `1` (`Constellation`).
    pub struct ConstellationRenderer {
        track_gen: u64,
        doc_rev: u64,
        vis_clock_s: f64,
        drift_clock_s: f64,
        last_line_idx: Option<usize>,
        last_line_end_ms: u64,
        cluster_id: u64,
        next_node_id: u64,
        font_scale: f32,
        backdrop_alpha: f32,
        flying_particles_enabled: bool,
        last_viewport_dip: (f32, f32),
        nodes: Vec<ConstellationNode>,
        ambient_stars: Vec<AmbientStarParticle>,
        audio: AudioModulation,
        star_core_bmp: Option<ID2D1Bitmap1>,
        star_halo_bmp: Option<ID2D1Bitmap1>,
        star_device_gen: u64,
        last_vibe_color: [f32; 4],
        halo_color_q: u32,
    }

    impl Default for ConstellationRenderer {
        fn default() -> Self {
            Self {
                track_gen: 0,
                doc_rev: 0,
                vis_clock_s: 0.0,
                drift_clock_s: 0.0,
                last_line_idx: None,
                last_line_end_ms: 0,
                cluster_id: 1,
                next_node_id: 1,
                font_scale: 1.0,
                backdrop_alpha: DEFAULT_BACKDROP_ALPHA,
                flying_particles_enabled: true,
                last_viewport_dip: (1280.0, 800.0),
                nodes: Vec::with_capacity(MAX_CONSTELLATION_NODES),
                ambient_stars: build_ambient_stars(),
                audio: AudioModulation::default(),
                star_core_bmp: None,
                star_halo_bmp: None,
                star_device_gen: 0,
                last_vibe_color: [0.95, 0.81, 0.76, 1.0],
                halo_color_q: 0,
            }
        }
    }

    impl ConstellationRenderer {
        pub fn with_backdrop_alpha(mut self, alpha: f32) -> Self {
            self.backdrop_alpha = alpha.clamp(0.0, 1.0);
            self
        }

        pub fn set_backdrop_enabled(&mut self, enabled: bool) {
            self.backdrop_alpha = if enabled { DEFAULT_BACKDROP_ALPHA } else { 0.0 };
        }

        pub fn set_flying_particles_enabled(&mut self, enabled: bool) {
            self.flying_particles_enabled = enabled;
        }

        pub fn node_count(&self) -> usize {
            self.nodes.len()
        }

        pub fn nodes(&self) -> &[ConstellationNode] {
            &self.nodes
        }

        pub fn clear_nodes(&mut self) {
            self.nodes.clear();
            self.last_line_idx = None;
            self.last_line_end_ms = 0;
            self.cluster_id = self.cluster_id.wrapping_add(1);
        }

        fn retire_all_unretired(&mut self) {
            let t = self.vis_clock_s;
            for n in &mut self.nodes {
                n.is_active = false;
                if n.retired_vis_s.is_none() {
                    n.retired_vis_s = Some(t);
                }
            }
        }

        fn prune_expired_and_enforce_cap(&mut self) {
            let t = self.vis_clock_s;
            self.nodes.retain(|n| match n.retired_vis_s {
                Some(rt) => (t - rt) < (RETIRE_FADE_SEC as f64 + 0.08),
                None => true,
            });
            while self.nodes.len() > MAX_CONSTELLATION_NODES {
                // Evict oldest retired node first; fallback to oldest node if pool saturates during rapid rap.
                if let Some(pos) = self.nodes.iter().position(|n| n.retired_vis_s.is_some()) {
                    self.nodes.remove(pos);
                } else {
                    self.nodes.remove(0);
                }
            }
        }

        fn spawn_word_node(
            &mut self,
            line_idx: usize,
            token_idx: usize,
            start_ms: u64,
            text: String,
            is_rtl: bool,
        ) {
            let id = self.next_node_id;
            self.next_node_id = self.next_node_id.wrapping_add(1);
            let h = hash_u64(id ^ (line_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let angle = ((h & 0xFFFF) as f32 / 65535.0) * TAU;
            let speed = 8.0 + (((h >> 16) & 0xFF) as f32 / 255.0) * 8.0; // ~8..16 DIP/s gentle initial drift
            let phase = (((h >> 24) & 0xFFFF) as f32 / 65535.0) * TAU;

            self.nodes.push(ConstellationNode {
                id,
                line_index: line_idx,
                token_index: token_idx,
                start_ms,
                cluster_id: self.cluster_id,
                text,
                is_rtl,
                text_w_dip: 80.0,
                text_h_dip: 32.0,
                anchor_x: 0.0,
                anchor_y: 0.0,
                side: StarSide::Above,
                placed: false,
                vx0: angle.cos() * speed,
                vy0: angle.sin() * speed * 0.7,
                float_phase: phase,
                born_vis_s: self.vis_clock_s,
                drift_clock_s: self.drift_clock_s,
                retired_vis_s: None,
                is_active: true,
                active_layout: None,
                trail_layout: None,
                glow_bmp: None,
                glow_pad_dip: 14.0,
            });
            self.prune_expired_and_enforce_cap();
        }

        fn sync_words(&mut self, eval: &SyncEvalResult) {
            let Some(doc) = eval.doc.as_ref() else {
                self.retire_all_unretired();
                return;
            };
            let Some(frame) = eval.frame.as_ref() else {
                self.retire_all_unretired();
                return;
            };
            if doc.instrumental || frame.in_instrumental {
                self.retire_all_unretired();
                self.last_line_idx = None;
                return;
            }
            let Some(line_idx) = frame.primary_line_index else {
                self.retire_all_unretired();
                self.last_line_idx = None;
                return;
            };
            let Some(line) = doc.lines.get(line_idx) else {
                return;
            };
            let trimmed = line.text.trim();
            if trimmed.is_empty() {
                self.retire_all_unretired();
                return;
            }

            let pos_ms = eval.effective_position_ms;
            if self.last_line_idx.is_some_and(|prev| line_idx < prev) {
                // Backward line jump (restart/seek) clears stale nodes and connections immediately.
                self.clear_nodes();
            }
            if self.last_line_idx != Some(line_idx) {
                let adjacent = self.last_line_idx.is_some_and(|prev| {
                    line_idx == prev + 1
                        && line.start_ms.saturating_sub(self.last_line_end_ms) <= 2200
                });
                self.retire_all_unretired();
                if !adjacent {
                    self.cluster_id = self.cluster_id.wrapping_add(1);
                }
                self.last_line_idx = Some(line_idx);
                self.last_line_end_ms = line.end_ms.unwrap_or(line.start_ms.saturating_add(3000));
            }

            // Reconcile revealed tokens strictly at genuine word/syllable timestamps; never reveal future words.
            let has_genuine_words =
                matches!(doc.sync_quality, SyncQuality::Word | SyncQuality::Syllable)
                    && line.tokens_provenance == TimingProvenance::GenuineProvider
                    && !line.tokens.is_empty();

            if has_genuine_words {
                let units: Vec<WordRevealUnit> = build_word_reveal_units(line);
                if !units.is_empty() {
                    let is_rtl = line.is_rtl();
                    // If a seek backwards happened inside this line, remove future nodes belonging to later tokens.
                    self.nodes.retain(|n| {
                        !(n.line_index == line_idx
                            && n.retired_vis_s.is_none()
                            && pos_ms < n.start_ms)
                    });
                    let revealed_count = units.iter().filter(|u| pos_ms >= u.start_ms).count();
                    let active_unit_idx = revealed_count.checked_sub(1);
                    let mut spawned_any = false;

                    for (u_idx, unit) in units.iter().take(revealed_count).enumerate() {
                        let already = self
                            .nodes
                            .iter_mut()
                            .find(|n| n.line_index == line_idx && n.token_index == u_idx);
                        if let Some(node) = already {
                            node.is_active = Some(u_idx) == active_unit_idx;
                            node.retired_vis_s = None;
                        } else {
                            let word = extract_unit_word(line, unit);
                            if !word.is_empty() {
                                self.spawn_word_node(line_idx, u_idx, unit.start_ms, word, is_rtl);
                                spawned_any = true;
                            }
                        }
                    }
                    if spawned_any || active_unit_idx.is_some() {
                        // Ensure exactly the latest revealed word in this cluster holds `is_active`.
                        for n in &mut self.nodes {
                            if n.line_index != line_idx || n.retired_vis_s.is_some() {
                                n.is_active = false;
                            } else {
                                n.is_active = Some(n.token_index) == active_unit_idx;
                            }
                        }
                    }
                    return;
                }
            }

            // Line-only timing fallback: spawn complete line node without fabricating word timings.
            let is_rtl = line.is_rtl();
            if let Some(node) = self
                .nodes
                .iter_mut()
                .find(|n| n.line_index == line_idx && n.token_index == 0)
            {
                node.is_active = true;
                node.retired_vis_s = None;
            } else {
                self.spawn_word_node(line_idx, 0, line.start_ms, trimmed.to_string(), is_rtl);
            }
            for n in &mut self.nodes {
                if n.line_index != line_idx {
                    n.is_active = false;
                }
            }
        }

        fn ensure_star_bitmaps(
            &mut self,
            d2d_dc: &ID2D1DeviceContext,
            device_gen: u64,
            vibe_color: [f32; 4],
        ) {
            let halo_q = quantize_rgba(vibe_color);
            if self.star_core_bmp.is_some()
                && self.star_halo_bmp.is_some()
                && self.star_device_gen == device_gen
                && self.halo_color_q == halo_q
            {
                return;
            }
            let core_px = build_diamond_star_core_bgra(STAR_BITMAP_PX);
            let halo_px = build_diamond_star_halo_bgra(STAR_BITMAP_PX, vibe_color);
            self.star_core_bmp = upload_premul_bgra_bitmap(d2d_dc, STAR_BITMAP_PX, &core_px);
            self.star_halo_bmp = upload_premul_bgra_bitmap(d2d_dc, STAR_BITMAP_PX, &halo_px);
            self.star_device_gen = device_gen;
            self.halo_color_q = halo_q;
        }
    }

    impl StyleRenderer for ConstellationRenderer {
        fn style_id(&self) -> LyricsRenderStyle {
            LyricsRenderStyle::Constellation
        }

        fn requires_opaque_fullscreen(&self) -> bool {
            self.backdrop_alpha >= 0.99
        }

        fn is_fullscreen_layout(&self) -> bool {
            true
        }

        fn clear_color(&self) -> D2D1_COLOR_F {
            D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: self.backdrop_alpha,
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
            self.clear_nodes();
        }

        fn on_seek_or_offset(&mut self, eval: &SyncEvalResult) {
            self.clear_nodes();
            self.sync_words(eval);
        }

        fn tick(&mut self, dt_sec: f32, eval: &SyncEvalResult) -> bool {
            let dt = clamp_dt(dt_sec);
            self.vis_clock_s += dt as f64;
            if eval.is_advancing {
                self.drift_clock_s += dt as f64;
                if self.flying_particles_enabled {
                    let speed_mul = 1.0 + 1.2 * self.audio.beat_pulse + 0.6 * self.audio.energy;
                    for p in &mut self.ambient_stars {
                        p.x_norm = (p.x_norm + p.vx_norm * speed_mul * dt).rem_euclid(1.0);
                        p.y_norm = (p.y_norm + p.vy_norm * speed_mul * dt).rem_euclid(1.0);
                        p.twinkle_phase = (p.twinkle_phase + dt * p.twinkle_hz * TAU) % TAU;
                    }
                }
            }
            self.audio = AudioModulation::from_beat(&eval.audio_beat);
            self.sync_words(eval);
            self.prune_expired_and_enforce_cap();

            let has_retiring = self.nodes.iter().any(|n| n.retired_vis_s.is_some());
            let has_entering = self
                .nodes
                .iter()
                .any(|n| (self.vis_clock_s - n.born_vis_s) < 0.25);
            let particles_busy = self.flying_particles_enabled && eval.is_advancing;
            !self.nodes.is_empty() && (eval.is_advancing || has_retiring || has_entering)
                || particles_busy
        }

        fn prepare_gpu(&mut self, ctx: &mut PrepareContext<'_>, eval: &SyncEvalResult) -> bool {
            let mut rebound = false;
            self.last_viewport_dip = ctx.viewport_dip;
            let vw = ctx.viewport_dip.0.max(480.0);
            let vh = ctx.viewport_dip.1.max(320.0);
            self.font_scale = (vh / 800.0).clamp(0.85, 1.25);
            let base_px = (31.0 * self.font_scale).max(14.0);
            let trail_px = (27.0 * self.font_scale).max(13.0);

            let vibe = derive_vibe_highlight(ctx.services.artwork.palette_colors());
            self.last_vibe_color = vibe;
            self.ensure_star_bitmaps(ctx.d2d_dc, ctx.services.device_generation, vibe);

            // First pass: measure/build typography layouts and bake contoured word glow bitmaps.
            let mut occupied: Vec<(f32, f32, f32, f32)> = Vec::with_capacity(self.nodes.len());
            for idx in 0..self.nodes.len() {
                if self.nodes[idx].active_layout.is_none() {
                    let text = self.nodes[idx].text.clone();
                    let is_rtl = self.nodes[idx].is_rtl;
                    let fmt_act = TypographyFormatSpec::new(
                        FontFamilyKind::SansSerif,
                        None,
                        base_px,
                        700,
                        false,
                        false,
                    );
                    let key_act = TypographyLayoutKey::new(
                        text.clone(),
                        fmt_act,
                        (vw * 0.45).max(200.0),
                        120.0,
                        ctx.dpi,
                        is_rtl,
                        &[],
                    );
                    let active_layout = ctx.services.typography.get_or_build_layout(key_act);

                    let fmt_tr = TypographyFormatSpec::new(
                        FontFamilyKind::SansSerif,
                        None,
                        trail_px,
                        700,
                        false,
                        false,
                    );
                    let key_tr = TypographyLayoutKey::new(
                        text,
                        fmt_tr,
                        (vw * 0.45).max(200.0),
                        120.0,
                        ctx.dpi,
                        is_rtl,
                        &[],
                    );
                    let trail_layout = ctx.services.typography.get_or_build_layout(key_tr);

                    if let Some(ref lay) = active_layout {
                        self.nodes[idx].text_w_dip = lay.overall_bounds.width.max(18.0);
                        self.nodes[idx].text_h_dip = lay.overall_bounds.height.max(20.0);
                    }
                    self.nodes[idx].active_layout = active_layout;
                    self.nodes[idx].trail_layout = trail_layout;
                }

                if !self.nodes[idx].placed {
                    let (ax, ay, side) = choose_node_placement(
                        &self.nodes[idx],
                        idx.checked_sub(1).and_then(|p| self.nodes.get(p)),
                        &occupied,
                        vw,
                        vh,
                    );
                    self.nodes[idx].anchor_x = ax;
                    self.nodes[idx].anchor_y = ay;
                    self.nodes[idx].side = side;
                    self.nodes[idx].placed = true;
                }

                let pos = node_live_pos(&self.nodes[idx], self.drift_clock_s);
                let wbox = word_box_for_node(&self.nodes[idx], pos);
                occupied.push((
                    wbox.0 - 16.0,
                    wbox.1 - 24.0,
                    wbox.0 + wbox.2 + 16.0,
                    wbox.1 + wbox.3 + 24.0,
                ));

                // Bake contoured glyph glow once per active/recent word via WordGlowCache.
                if self.nodes[idx].glow_bmp.is_none()
                    && let Some(ref layout) = self.nodes[idx].active_layout
                {
                    let pad = 12.0_f32;
                    let scale = (ctx.dpi / 96.0).max(1.0);
                    let bmp_w = ((layout.overall_bounds.width + pad * 2.0) * scale)
                        .ceil()
                        .clamp(4.0, 2048.0) as u32;
                    let bmp_h = ((layout.overall_bounds.height + pad * 2.0) * scale)
                        .ceil()
                        .clamp(4.0, 512.0) as u32;
                    let glow_col = D2D1_COLOR_F {
                        r: vibe[0],
                        g: vibe[1],
                        b: vibe[2],
                        a: 0.85,
                    };
                    let key = WordGlowKey {
                        track_generation: eval.track_generation,
                        line_index: self.nodes[idx].line_index as u32,
                        token_index: self.nodes[idx].token_index as u32,
                        font_size_q: (base_px * 10.0).round() as u32,
                        glow_radius_q: 38,
                        color_rgba: quantize_rgba(vibe),
                        dpi_q: ctx.dpi.round() as u32,
                        width_px: bmp_w,
                        height_px: bmp_h,
                    };
                    if let Some((bmp, _fresh)) = ctx
                        .services
                        .word_glow
                        .get_or_bake_text_glow(ctx.d2d_dc, key, layout, glow_col, 3.8, pad, ctx.dpi)
                    {
                        self.nodes[idx].glow_bmp = Some(bmp);
                        self.nodes[idx].glow_pad_dip = pad;
                        rebound = true;
                    }
                }
            }
            rebound
        }

        fn render(&mut self, frame: &mut RenderFrameContext<'_>, eval: &SyncEvalResult) {
            let vw = frame.viewport_dip.0.max(480.0);
            let vh = frame.viewport_dip.1.max(320.0);
            let vibe = self.last_vibe_color;

            // SAFETY: Valid active Direct2D RenderTarget + DeviceContext inside BeginDraw/EndDraw.
            unsafe {
                if !crate::coordinator::COVER_ART_BACKDROP_ACTIVE
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    frame.d2d_rt.Clear(Some(&self.clear_color()));
                }

                // Layer 1: Optional 20 ambient roaming 4-point diamond star sprites beneath constellation lines.
                if self.flying_particles_enabled {
                    let core_opt = self.star_core_bmp.as_ref();
                    let halo_opt = self.star_halo_bmp.as_ref();
                    if let Some(core_bmp) = core_opt {
                        let d2d_core: &windows::Win32::Graphics::Direct2D::ID2D1Bitmap =
                            &core_bmp.cast().unwrap();
                        let d2d_halo = halo_opt.and_then(|h| {
                            h.cast::<windows::Win32::Graphics::Direct2D::ID2D1Bitmap>()
                                .ok()
                        });
                        for p in &self.ambient_stars {
                            let tw = 0.25 + 0.58 * (0.5 + 0.5 * p.twinkle_phase.sin());
                            let sz = (p.size_dip * (1.0 + 0.14 * self.audio.beat_pulse))
                                .clamp(8.0, 26.0);
                            let px = p.x_norm * vw;
                            let py = p.y_norm * vh;
                            if let Some(ref hb) = d2d_halo {
                                let hsz = sz * 1.45;
                                let h_dst = D2D_RECT_F {
                                    left: px - hsz * 0.5,
                                    top: py - hsz * 0.5,
                                    right: px + hsz * 0.5,
                                    bottom: py + hsz * 0.5,
                                };
                                frame.d2d_rt.DrawBitmap(
                                    hb,
                                    Some(&h_dst),
                                    tw * 0.35,
                                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                    None,
                                );
                            }
                            let dst = D2D_RECT_F {
                                left: px - sz * 0.5,
                                top: py - sz * 0.5,
                                right: px + sz * 0.5,
                                bottom: py + sz * 0.5,
                            };
                            frame.d2d_rt.DrawBitmap(
                                d2d_core,
                                Some(&dst),
                                tw,
                                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                None,
                            );
                        }
                    }
                }

                if self.nodes.is_empty() {
                    return;
                }

                // Compute current animated state per node.
                struct DrawInfo {
                    pos: (f32, f32),
                    alpha: f32,
                    pop: f32,
                }
                let infos: Vec<DrawInfo> = self
                    .nodes
                    .iter()
                    .map(|n| {
                        let pos = node_live_pos(n, self.drift_clock_s);
                        let u_born = (self.vis_clock_s - n.born_vis_s).max(0.0) as f32;
                        let u_ret = n
                            .retired_vis_s
                            .map(|rt| (self.vis_clock_s - rt).max(0.0) as f32)
                            .unwrap_or(0.0);
                        let role_alpha = if n.is_active {
                            1.0
                        } else if n.retired_vis_s.is_none() {
                            0.82
                        } else {
                            0.62
                        };
                        let alpha = smoothstep(0.0, 0.11, u_born)
                            * (1.0 - smoothstep(0.0, RETIRE_FADE_SEC, u_ret))
                            * role_alpha;
                        let pop = if n.is_active {
                            1.0 + 0.08 * (-u_born / 0.14).exp()
                        } else {
                            1.0
                        };
                        DrawInfo { pos, alpha, pop }
                    })
                    .collect();

                // Layer 2: Connecting straight lines strictly between sequential star-anchor centers.
                for w in self.nodes.windows(2).enumerate() {
                    let (i, pair) = w;
                    if pair[0].cluster_id != pair[1].cluster_id {
                        continue;
                    }
                    let a = infos[i].pos;
                    let b = infos[i + 1].pos;
                    let dist = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
                    let span_fade = 1.0 - smoothstep(0.42 * vw, 0.78 * vw, dist);
                    let newest_boost = if pair[1].is_active { 0.78 } else { 0.54 };
                    let edge_alpha =
                        newest_boost * infos[i].alpha.min(infos[i + 1].alpha) * span_fade;
                    if edge_alpha <= 0.01 {
                        continue;
                    }
                    let line_col = D2D1_COLOR_F {
                        r: lerp(vibe[0], 1.0, 0.18),
                        g: lerp(vibe[1], 1.0, 0.18),
                        b: lerp(vibe[2], 1.0, 0.18),
                        a: edge_alpha,
                    };
                    if let Ok(brush) = frame.d2d_dc.CreateSolidColorBrush(&line_col, None)
                        && let Ok(b_iface) = brush.cast::<ID2D1Brush>()
                    {
                        frame.d2d_rt.DrawLine(
                            Vector2 { X: a.0, Y: a.1 },
                            Vector2 { X: b.0, Y: b.1 },
                            &b_iface,
                            if pair[1].is_active { 1.95 } else { 1.55 },
                            None,
                        );
                    }
                }

                // Layer 3: Contoured word glow, crisp word text, and 4-point diamond star flares.
                for (i, n) in self.nodes.iter().enumerate() {
                    let info = &infos[i];
                    if info.alpha <= 0.01 {
                        continue;
                    }
                    let (wx, wy, _ww, _wh) = word_box_for_node(n, info.pos);
                    let layout_opt = if n.is_active {
                        n.active_layout.as_ref().or(n.trail_layout.as_ref())
                    } else {
                        n.trail_layout.as_ref().or(n.active_layout.as_ref())
                    };
                    if let Some(layout) = layout_opt {
                        // Active words render contoured glow bitmap behind crisp text (`_draw_letter_glow`).
                        if n.is_active
                            && let Some(ref glow) = n.glow_bmp
                            && let Ok(glow_base) =
                                glow.cast::<windows::Win32::Graphics::Direct2D::ID2D1Bitmap>()
                        {
                            // GetSize() already returns DIPs matching bitmap DPI, so do not divide by dpi again.
                            let g_sz = glow.GetSize();
                            let gw_dip = g_sz.width;
                            let gh_dip = g_sz.height;
                            let dst = D2D_RECT_F {
                                left: wx - n.glow_pad_dip,
                                top: wy - n.glow_pad_dip,
                                right: wx - n.glow_pad_dip + gw_dip,
                                bottom: wy - n.glow_pad_dip + gh_dip,
                            };
                            frame.d2d_rt.DrawBitmap(
                                &glow_base,
                                Some(&dst),
                                (info.alpha * 0.85).clamp(0.0, 1.0),
                                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                None,
                            );
                        }

                        // Text foreground ink: bright pearl-vibe for active, slightly softer for trailing.
                        let text_col = if n.is_active {
                            D2D1_COLOR_F {
                                r: lerp(1.0, vibe[0], 0.36),
                                g: lerp(1.0, vibe[1], 0.36),
                                b: lerp(1.0, vibe[2], 0.36),
                                a: info.alpha,
                            }
                        } else {
                            let age_dim = (info.alpha / 0.82).clamp(0.35, 1.0);
                            D2D1_COLOR_F {
                                r: lerp(0.76, vibe[0], age_dim * 0.65),
                                g: lerp(0.76, vibe[1], age_dim * 0.65),
                                b: lerp(0.78, vibe[2], age_dim * 0.65),
                                a: info.alpha,
                            }
                        };
                        if let Ok(brush) = frame.d2d_dc.CreateSolidColorBrush(&text_col, None)
                            && let Ok(b_iface) = brush.cast::<ID2D1Brush>()
                        {
                            let mut old_tf = windows_numerics::Matrix3x2::identity();
                            if n.is_active && (info.pop - 1.0).abs() > 0.002 {
                                frame.d2d_rt.GetTransform(&mut old_tf);
                                let cx = wx + n.text_w_dip * 0.5;
                                let cy = wy + n.text_h_dip * 0.5;
                                let scale_tf = windows_numerics::Matrix3x2::translation(-cx, -cy)
                                    * windows_numerics::Matrix3x2::scale(info.pop, info.pop)
                                    * windows_numerics::Matrix3x2::translation(cx, cy);
                                frame.d2d_rt.SetTransform(&(scale_tf * old_tf));
                            }
                            let origin = (wx - layout.overall_bounds.left, wy);
                            // Draw with ENABLE_COLOR_FONT so emojis render natively in color.
                            layout.draw_isolated_with_options(
                                frame.d2d_rt,
                                origin,
                                &b_iface,
                                &[],
                                true,
                            );
                            if n.is_active && (info.pop - 1.0).abs() > 0.002 {
                                frame.d2d_rt.SetTransform(&old_tf);
                            }
                        }
                    }

                    // Draw star-anchor flare (active: large halo + sharp diamond core; trailing: pinpoint).
                    let beat_boost = if eval.is_advancing && n.is_active {
                        1.0 + 0.14 * self.audio.beat_pulse + 0.05 * self.audio.energy
                    } else {
                        1.0
                    };
                    let u_born = (self.vis_clock_s - n.born_vis_s).max(0.0) as f32;
                    let star_diam = if n.is_active {
                        30.0 * (1.0 + 0.18 * (-u_born / 0.14).exp()) * beat_boost
                    } else {
                        12.0
                    };
                    let (sx, sy) = info.pos;
                    if let Some(ref halo) = self.star_halo_bmp
                        && let Ok(hb) =
                            halo.cast::<windows::Win32::Graphics::Direct2D::ID2D1Bitmap>()
                    {
                        let halo_diam = if n.is_active {
                            star_diam * 1.95
                        } else {
                            star_diam * 1.55
                        };
                        let h_alpha = if n.is_active {
                            info.alpha * 0.88
                        } else {
                            info.alpha * 0.35
                        };
                        let h_dst = D2D_RECT_F {
                            left: sx - halo_diam * 0.5,
                            top: sy - halo_diam * 0.5,
                            right: sx + halo_diam * 0.5,
                            bottom: sy + halo_diam * 0.5,
                        };
                        frame.d2d_rt.DrawBitmap(
                            &hb,
                            Some(&h_dst),
                            h_alpha.clamp(0.0, 1.0),
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                    if let Some(ref core) = self.star_core_bmp
                        && let Ok(cb) =
                            core.cast::<windows::Win32::Graphics::Direct2D::ID2D1Bitmap>()
                    {
                        let c_dst = D2D_RECT_F {
                            left: sx - star_diam * 0.5,
                            top: sy - star_diam * 0.5,
                            right: sx + star_diam * 0.5,
                            bottom: sy + star_diam * 0.5,
                        };
                        frame.d2d_rt.DrawBitmap(
                            &cb,
                            Some(&c_dst),
                            info.alpha.clamp(0.0, 1.0),
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                }
                let _ = D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT;
            }
        }

        fn invalidate_dpi(&mut self, _new_dpi: f32, viewport_dip: (f32, f32)) {
            self.last_viewport_dip = viewport_dip;
            for n in &mut self.nodes {
                n.active_layout = None;
                n.trail_layout = None;
                n.glow_bmp = None;
            }
        }

        fn release_gpu_resources(&mut self) {
            self.star_core_bmp = None;
            self.star_halo_bmp = None;
            for n in &mut self.nodes {
                n.active_layout = None;
                n.trail_layout = None;
                n.glow_bmp = None;
            }
        }
    }

    #[inline]
    fn lerp(a: f32, b: f32, t: f32) -> f32 {
        a + (b - a) * t.clamp(0.0, 1.0)
    }

    fn hash_u64(mut x: u64) -> u64 {
        x ^= x >> 30;
        x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^ (x >> 31)
    }

    fn quantize_rgba(c: [f32; 4]) -> u32 {
        let q = |v: f32| -> u32 { (v.clamp(0.0, 1.0) * 255.0).round() as u32 };
        (q(c[0]) << 24) | (q(c[1]) << 16) | (q(c[2]) << 8) | q(c[3])
    }

    fn derive_vibe_highlight(palette: ([f32; 4], [f32; 4])) -> [f32; 4] {
        let (p0, p1) = palette;
        // Prefer primary hot artwork swatch (`p0`) when vivid; fall back to `p1` or mint pearl.
        let mut c = if (p0[0] - p0[1]).abs() + (p0[1] - p0[2]).abs() > 0.08 {
            p0
        } else if (p1[0] - p1[1]).abs() + (p1[1] - p1[2]).abs() > 0.08 {
            p1
        } else {
            [0.72, 0.96, 0.88, 1.0]
        };
        // Lift luminance cleanly into high-contrast celestial range [0.76..0.98] over dark backdrop.
        let luma = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
        if luma < 0.76 {
            let boost = ((0.76 - luma) / (1.0 - luma).max(0.05)).clamp(0.0, 0.75);
            c[0] = lerp(c[0], 1.0, boost);
            c[1] = lerp(c[1], 1.0, boost);
            c[2] = lerp(c[2], 1.0, boost);
        }
        [c[0], c[1], c[2], 1.0]
    }

    fn extract_unit_word(line: &LyricLine, unit: &WordRevealUnit) -> String {
        let (canonical, _, _) = align_tokens_to_graphemes(line);
        let s = canonical
            .get(unit.byte_start..unit.byte_end)
            .unwrap_or("")
            .trim();
        s.to_string()
    }

    pub fn node_live_pos(node: &ConstellationNode, current_drift_clock_s: f64) -> (f32, f32) {
        let u = (current_drift_clock_s - node.drift_clock_s).max(0.0) as f32;
        let k_g = 1.6_f32;
        let glide = (1.0 - (-k_g * u).exp()) / k_g;
        let x = node.anchor_x + node.vx0 * glide + 4.5 * (0.85 * u + node.float_phase).sin();
        let y = node.anchor_y + node.vy0 * glide + 3.5 * (1.05 * u + 0.7 * node.float_phase).cos();
        (x, y)
    }

    pub fn word_box_for_node(
        node: &ConstellationNode,
        star_pos: (f32, f32),
    ) -> (f32, f32, f32, f32) {
        let w = node.text_w_dip.max(18.0);
        let h = node.text_h_dip.max(20.0);
        let x = star_pos.0 - w * 0.5;
        let y = match node.side {
            StarSide::Above => star_pos.1 + STAR_WORD_GAP_DIP,
            StarSide::Below => star_pos.1 - STAR_WORD_GAP_DIP - h,
        };
        (x, y, w, h)
    }

    /// Collision-aware candidate placement inside safe desktop interior bounds.
    pub fn choose_node_placement(
        node: &ConstellationNode,
        prev: Option<&ConstellationNode>,
        occupied: &[(f32, f32, f32, f32)],
        vw: f32,
        vh: f32,
    ) -> (f32, f32, StarSide) {
        let w = node.text_w_dip.max(24.0);
        let h = node.text_h_dip.max(22.0);
        let min_x = (vw * 0.14).max(w * 0.5 + 24.0);
        let max_x = (vw * 0.86).min(vw - w * 0.5 - 24.0).max(min_x + 10.0);
        let min_y = (vh * 0.22).max(h + STAR_WORD_GAP_DIP + 28.0);
        let max_y = (vh * 0.86)
            .min(vh - h - STAR_WORD_GAP_DIP - 28.0)
            .max(min_y + 10.0);

        let same_cluster_prev = prev.filter(|p| p.cluster_id == node.cluster_id && p.placed);
        let h_seed = hash_u64(node.id.wrapping_mul(0xD6E8_FEB8_6659_FD93));

        let mut best_score = f32::NEG_INFINITY;
        let mut best = (vw * 0.5, vh * 0.52, StarSide::Above);

        const CANDIDATES: usize = 24;
        for c_idx in 0..CANDIDATES {
            let sub_h = hash_u64(h_seed ^ (c_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let u0 = (sub_h & 0xFFFF) as f32 / 65535.0;
            let u1 = ((sub_h >> 16) & 0xFFFF) as f32 / 65535.0;

            let (cx, cy) = if let Some(p) = same_cluster_prev {
                let min_step = ((p.text_w_dip + w) * 0.5 + 88.0).max(vw * 0.15);
                let max_step = (vw * 0.34).max(min_step + 72.0);
                let dist = min_step + (max_step - min_step) * u0;
                let h_step = if p.anchor_x > vw * 0.62 {
                    -0.35 - 0.65 * u1
                } else if p.anchor_x < vw * 0.38 {
                    0.35 + 0.65 * u1
                } else if u1 < 0.5 {
                    -(0.35 + u1 * 1.3)
                } else {
                    0.35 + (u1 - 0.5) * 1.3
                };
                let v_hash = ((sub_h >> 32) & 0xFFFF) as f32 / 65535.0;
                let v_step = if p.anchor_y > vh * 0.62 {
                    -(0.28 + 0.72 * v_hash)
                } else if p.anchor_y < vh * 0.36 {
                    0.28 + 0.72 * v_hash
                } else {
                    (v_hash - 0.5) * 1.6
                };
                let norm = h_step.hypot(v_step).max(0.25);
                let raw_x = p.anchor_x + (h_step / norm) * dist;
                let raw_y = p.anchor_y + (v_step / norm) * (dist * 0.68);
                (raw_x.clamp(min_x, max_x), raw_y.clamp(min_y, max_y))
            } else {
                let rx = vw * (0.18 + 0.64 * u0);
                let ry = vh * (0.28 + 0.48 * u1);
                (rx.clamp(min_x, max_x), ry.clamp(min_y, max_y))
            };

            for side in [StarSide::Above, StarSide::Below] {
                let box_x0 = cx - w * 0.5;
                let box_y0 = match side {
                    StarSide::Above => cy + STAR_WORD_GAP_DIP,
                    StarSide::Below => cy - STAR_WORD_GAP_DIP - h,
                };
                let box_x1 = box_x0 + w;
                let box_y1 = box_y0 + h;
                if box_x0 < 24.0 || box_x1 > vw - 24.0 || box_y0 < 24.0 || box_y1 > vh - 24.0 {
                    continue;
                }

                let mut min_clear = 10_000.0_f32;
                let mut overlap_pen = 0.0_f32;
                for &(ox0, oy0, ox1, oy1) in occupied {
                    let dx = (box_x0 - ox1).max(ox0 - box_x1).max(0.0);
                    let dy = (box_y0 - oy1).max(oy0 - box_y1).max(0.0);
                    let d = (dx * dx + dy * dy).sqrt();
                    min_clear = min_clear.min(d);
                    if dx <= 0.0 && dy <= 0.0 {
                        let ix = box_x1.min(ox1) - box_x0.max(ox0);
                        let iy = box_y1.min(oy1) - box_y0.max(oy0);
                        overlap_pen += 500.0 + ix.max(0.0) * iy.max(0.0) * 0.05;
                    }
                }
                let alternating_bonus = if same_cluster_prev.is_some_and(|p| p.side != side) {
                    18.0
                } else {
                    0.0
                };
                let score = min_clear.min(340.0) + alternating_bonus - overlap_pen;
                if score > best_score {
                    best_score = score;
                    best = (cx, cy, side);
                }
            }
        }
        best
    }

    fn build_ambient_stars() -> Vec<AmbientStarParticle> {
        let mut out = Vec::with_capacity(FLYING_STAR_COUNT);
        for i in 0..FLYING_STAR_COUNT {
            let h = hash_u64((i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let u0 = (h & 0xFFFF) as f32 / 65535.0;
            let u1 = ((h >> 16) & 0xFFFF) as f32 / 65535.0;
            let u2 = ((h >> 32) & 0xFFFF) as f32 / 65535.0;
            let u3 = ((h >> 48) & 0xFFFF) as f32 / 65535.0;
            let ang = u2 * TAU;
            let spd = 0.006 + u3 * 0.014;
            out.push(AmbientStarParticle {
                x_norm: u0,
                y_norm: u1,
                vx_norm: ang.cos() * spd,
                vy_norm: ang.sin() * spd,
                size_dip: 8.5 + u3 * 13.5,
                twinkle_phase: u0 * TAU,
                twinkle_hz: 0.35 + u2 * 0.65,
            });
        }
        out
    }

    /// Generates the crisp white concave 4-point diamond star core (`96x96` premul BGRA8).
    pub fn build_diamond_star_core_bgra(size_px: u32) -> Vec<u8> {
        let mut out = vec![0u8; (size_px * size_px * 4) as usize];
        let inv_half = 2.0 / size_px as f32;
        let aa = inv_half * 1.1;
        let tip_r = 0.88_f32;
        for y in 0..size_px {
            for x in 0..size_px {
                let nx = (x as f32 + 0.5) * inv_half - 1.0;
                let ny = (y as f32 + 0.5) * inv_half - 1.0;
                // Concave 4-point astroid/diamond boundary (`|x/R|^0.52 + |y/R|^0.52 <= 1`)
                // normalized by gradient norm so extreme needle tips stay anti-aliased at any size.
                let p = 0.52_f32;
                let u = nx.abs() / tip_r;
                let v = ny.abs() / tip_r;
                let ax = u.powf(p);
                let ay = v.powf(p);
                let shape = ax + ay - 1.0;
                let gx = if u > 1e-4 {
                    p / tip_r * u.powf(p - 1.0)
                } else {
                    4.5
                };
                let gy = if v > 1e-4 {
                    p / tip_r * v.powf(p - 1.0)
                } else {
                    4.5
                };
                let sdf = shape / gx.hypot(gy).clamp(0.85, 4.5);
                let core_alpha = smoothstep(aa * 1.25, -aa * 0.85, sdf);
                let r = (nx * nx + ny * ny).sqrt();
                let center_hot = (-r * r * 14.0).exp() * 0.95;
                let a = (core_alpha + center_hot * (1.0 - r).max(0.0)).clamp(0.0, 1.0);
                let au = (a * 255.0).round() as u8;
                let idx = ((y * size_px + x) * 4) as usize;
                // Crisp near-pure white (`254, 254, 254`) premultiplied cleanly.
                out[idx] = au;
                out[idx + 1] = au;
                out[idx + 2] = au;
                out[idx + 3] = au;
            }
        }
        out
    }

    /// Generates the tinted radial outer glow halo paired behind active 4-point diamond stars.
    pub fn build_diamond_star_halo_bgra(size_px: u32, tint: [f32; 4]) -> Vec<u8> {
        let mut out = vec![0u8; (size_px * size_px * 4) as usize];
        let inv_half = 2.0 / size_px as f32;
        for y in 0..size_px {
            for x in 0..size_px {
                let nx = (x as f32 + 0.5) * inv_half - 1.0;
                let ny = (y as f32 + 0.5) * inv_half - 1.0;
                let r = (nx * nx + ny * ny).sqrt();
                let radial = (-r * r * 4.5).exp() * (1.0 - r.clamp(0.0, 1.0)).powf(0.45);
                let cross = ((-ny.abs() * 9.0).exp() * (1.0 - nx.abs()).max(0.0)
                    + (-nx.abs() * 9.0).exp() * (1.0 - ny.abs()).max(0.0))
                    * 0.25;
                let a = ((radial * 0.85) + cross).clamp(0.0, 1.0);
                let au = (a * 255.0).round() as u8;
                let conv =
                    |ch: f32| -> u8 { ((ch.clamp(0.0, 1.0) * (au as f32)).round() as u8).min(au) };
                let idx = ((y * size_px + x) * 4) as usize;
                out[idx] = conv(tint[2]);
                out[idx + 1] = conv(tint[1]);
                out[idx + 2] = conv(tint[0]);
                out[idx + 3] = au;
            }
        }
        out
    }

    fn upload_premul_bgra_bitmap(
        d2d_dc: &ID2D1DeviceContext,
        size_px: u32,
        bgra: &[u8],
    ) -> Option<ID2D1Bitmap1> {
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            ..Default::default()
        };
        let size = windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U {
            width: size_px,
            height: size_px,
        };
        // SAFETY: Valid COM DeviceContext and immutable `[u8]` slice matching `size_px * size_px * 4`.
        unsafe {
            d2d_dc
                .CreateBitmap(size, Some(bgra.as_ptr().cast()), size_px * 4, &props)
                .ok()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::model::{LyricToken, LyricsFormat};
        use crate::sync::SyncEngine;

        fn word_sync_doc() -> LyricsDocument {
            let mut doc = LyricsDocument {
                provider_id: "test".into(),
                format: LyricsFormat::EnhancedLrc,
                sync_quality: SyncQuality::Word,
                timing_provenance: TimingProvenance::GenuineProvider,
                match_confidence: 1.0,
                matched_title: None,
                matched_artist: None,
                matched_duration_ms: None,
                attribution: None,
                instrumental: false,
                instrumental_intervals: Vec::new(),
                lines: Vec::new(),
            };
            let words = [
                ("We", 0u64, 350u64),
                ("rise", 350, 700),
                ("beyond", 700, 1050),
                ("the", 1050, 1400),
                ("horizon", 1400, 1800),
            ];
            let mut text = String::new();
            let mut tokens = Vec::new();
            for (i, &(w, s, e)) in words.iter().enumerate() {
                if i > 0 {
                    text.push(' ');
                }
                text.push_str(w);
                tokens.push(LyricToken {
                    start_ms: s,
                    end_ms: Some(e),
                    text: w.into(),
                    is_background: false,
                    is_syllable: false,
                });
            }
            doc.lines.push(LyricLine {
                start_ms: 0,
                end_ms: Some(2000),
                text,
                agent: crate::model::VocalAgent::Main,
                translation: None,
                transliteration: None,
                is_background: false,
                tokens,
                tokens_provenance: TimingProvenance::GenuineProvider,
            });
            doc
        }

        #[test]
        fn constellation_reveals_words_at_timestamps_without_future_leak() {
            let doc = std::sync::Arc::new(word_sync_doc());
            let mut eng = SyncEngine::new();
            eng.set_document(Some(doc.clone()));

            let mut r = ConstellationRenderer::default();
            r.on_track_changed(1, 1, Some(&doc), None);

            for (pos_ms, expected) in [
                (100u64, vec!["We"]),
                (400, vec!["We", "rise"]),
                (750, vec!["We", "rise", "beyond"]),
                (1100, vec!["We", "rise", "beyond", "the"]),
                (1450, vec!["We", "rise", "beyond", "the", "horizon"]),
            ] {
                let eval = SyncEvalResult {
                    track_generation: 1,
                    doc_revision: 1,
                    effective_position_ms: pos_ms,
                    is_advancing: true,
                    doc: Some(doc.clone()),
                    frame: Some(eng.query(pos_ms)),
                    ..Default::default()
                };
                r.tick(1.0 / 60.0, &eval);
                let got: Vec<&str> = r.nodes().iter().map(|n| n.text.as_str()).collect();
                assert_eq!(got, expected, "mismatch at {pos_ms}ms");
                assert_eq!(
                    r.nodes().iter().filter(|n| n.is_active).count(),
                    1,
                    "exactly one active node at {pos_ms}ms"
                );
                assert!(r.nodes().last().unwrap().is_active);
            }

            // Seek backwards to 400ms must prune future nodes immediately.
            let seek_eval = SyncEvalResult {
                track_generation: 1,
                doc_revision: 1,
                effective_position_ms: 400,
                is_advancing: false,
                doc: Some(doc.clone()),
                frame: Some(eng.query(400)),
                ..Default::default()
            };
            r.on_seek_or_offset(&seek_eval);
            let got: Vec<&str> = r.nodes().iter().map(|n| n.text.as_str()).collect();
            assert_eq!(got, vec!["We", "rise"]);
        }

        #[test]
        fn constellation_pause_freezes_drift_and_diamond_sprite_is_crisp() {
            let n = ConstellationNode {
                id: 7,
                line_index: 0,
                token_index: 0,
                start_ms: 0,
                cluster_id: 1,
                text: "star".into(),
                is_rtl: false,
                text_w_dip: 54.0,
                text_h_dip: 28.0,
                anchor_x: 420.0,
                anchor_y: 360.0,
                side: StarSide::Above,
                placed: true,
                vx0: 12.0,
                vy0: -8.0,
                float_phase: 0.9,
                born_vis_s: 0.0,
                drift_clock_s: 0.0,
                retired_vis_s: None,
                is_active: true,
                active_layout: None,
                trail_layout: None,
                glow_bmp: None,
                glow_pad_dip: 14.0,
            };
            let p1 = node_live_pos(&n, 1.25);
            let p2 = node_live_pos(&n, 1.25);
            assert_eq!(p1, p2, "paused drift_clock_s must freeze node coordinates");

            let core = build_diamond_star_core_bgra(64);
            // Center pixel must be white-hot; diagonal corner must be transparent; tip must be lit.
            let c_idx = ((32 * 64 + 32) * 4) as usize;
            let corner_idx = ((2 * 64 + 2) * 4) as usize;
            let tip_idx = ((5 * 64 + 32) * 4) as usize;
            assert!(core[c_idx + 3] > 240);
            assert_eq!(core[corner_idx + 3], 0);
            assert!(core[tip_idx + 3] > 40);
        }

        #[test]
        fn constellation_collision_avoidance_stays_inside_safe_stage() {
            let mut occupied = Vec::new();
            let mut prev: Option<ConstellationNode> = None;
            for i in 0..16 {
                let mut n = ConstellationNode {
                    id: (i + 1) as u64,
                    line_index: 0,
                    token_index: i,
                    start_ms: (i as u64) * 200,
                    cluster_id: 1,
                    text: format!("word{i}"),
                    is_rtl: false,
                    text_w_dip: 64.0,
                    text_h_dip: 28.0,
                    anchor_x: 0.0,
                    anchor_y: 0.0,
                    side: StarSide::Above,
                    placed: false,
                    vx0: 0.0,
                    vy0: 0.0,
                    float_phase: 0.0,
                    born_vis_s: 0.0,
                    drift_clock_s: 0.0,
                    retired_vis_s: None,
                    is_active: true,
                    active_layout: None,
                    trail_layout: None,
                    glow_bmp: None,
                    glow_pad_dip: 14.0,
                };
                let (ax, ay, side) =
                    choose_node_placement(&n, prev.as_ref(), &occupied, 1280.0, 800.0);
                n.anchor_x = ax;
                n.anchor_y = ay;
                n.side = side;
                n.placed = true;
                let (bx, by, bw, bh) = word_box_for_node(&n, (ax, ay));
                assert!(bx >= 20.0 && bx + bw <= 1260.0);
                assert!(by >= 20.0 && by + bh <= 780.0);
                occupied.push((bx - 8.0, by - 12.0, bx + bw + 8.0, by + bh + 12.0));
                prev = Some(n);
            }
        }

        #[test]
        fn constellation_30_consecutive_restarts_and_seeks_reconstruct_cleanly() {
            let mut doc = word_sync_doc();
            doc.lines.push(LyricLine {
                start_ms: 4_000,
                end_ms: Some(8_000),
                text: "stars collide tonight".into(),
                agent: crate::model::VocalAgent::Main,
                translation: None,
                transliteration: None,
                is_background: false,
                tokens: vec![
                    LyricToken {
                        start_ms: 4_000,
                        end_ms: Some(5_000),
                        text: "stars".into(),
                        is_background: false,
                        is_syllable: false,
                    },
                    LyricToken {
                        start_ms: 5_000,
                        end_ms: Some(6_000),
                        text: "collide".into(),
                        is_background: false,
                        is_syllable: false,
                    },
                    LyricToken {
                        start_ms: 6_000,
                        end_ms: Some(7_800),
                        text: "tonight".into(),
                        is_background: false,
                        is_syllable: false,
                    },
                ],
                tokens_provenance: TimingProvenance::GenuineProvider,
            });
            let doc = std::sync::Arc::new(doc);
            let mut eng = SyncEngine::new();
            eng.set_document(Some(doc.clone()));
            let mut r = ConstellationRenderer::default();
            assert_eq!(r.clear_color().a, 1.0);
            assert!(r.requires_opaque_fullscreen());
            r.set_backdrop_enabled(false);
            assert_eq!(r.clear_color().a, 0.0);
            assert!(!r.requires_opaque_fullscreen());
            r.set_backdrop_enabled(true);
            assert_eq!(r.clear_color().a, 1.0);

            r.on_track_changed(1, 1, Some(&doc), None);
            let mut eval_at = |pos_ms: u64, playing: bool, seek_epoch: u64| SyncEvalResult {
                track_generation: 1,
                doc_revision: 1,
                seek_epoch,
                effective_position_ms: pos_ms,
                is_advancing: playing,
                doc: Some(doc.clone()),
                frame: Some(eng.query(pos_ms)),
                ..Default::default()
            };

            let mut seek_epoch = 0u64;
            for i in 0..32u64 {
                // Advance to line 1 ("stars collide tonight") in the middle of the track.
                let mid = eval_at(5_200, true, seek_epoch);
                r.tick(1.0 / 60.0, &mid);
                assert!(r.nodes().iter().any(|n| n.text == "collide"));

                // Restart directly to 100ms ("We"), alternating explicit seek callback and direct line regression.
                seek_epoch += 1;
                let restart = eval_at(100, i % 3 != 0, seek_epoch);
                if i % 2 == 0 {
                    r.on_seek_or_offset(&restart);
                } else {
                    r.tick(1.0 / 60.0, &restart);
                }
                let got: Vec<&str> = r.nodes().iter().map(|n| n.text.as_str()).collect();
                assert_eq!(got, vec!["We"], "stale nodes leaked on restart #{i}");

                // Forward seek to 7_000ms then backward seek while paused to 400ms ("We", "rise").
                seek_epoch += 1;
                let fwd = eval_at(6_500, true, seek_epoch);
                r.on_seek_or_offset(&fwd);
                assert_eq!(
                    r.nodes()
                        .iter()
                        .map(|n| n.text.as_str())
                        .collect::<Vec<_>>(),
                    vec!["stars", "collide", "tonight"]
                );

                seek_epoch += 1;
                let paused_bwd = eval_at(400, false, seek_epoch);
                r.on_seek_or_offset(&paused_bwd);
                r.tick(1.0 / 60.0, &paused_bwd);
                assert_eq!(
                    r.nodes()
                        .iter()
                        .map(|n| n.text.as_str())
                        .collect::<Vec<_>>(),
                    vec!["We", "rise"]
                );
            }
        }
    }
}
